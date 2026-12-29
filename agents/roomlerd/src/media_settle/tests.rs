// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5465 — the rule on modelled paths, in virtual time, and on the field's
//! windows. A path is fluid: what is handed waits in one queue, leaves at the
//! path's rate, and is acknowledged a round trip later.

use super::*;

/// The field's settle key frame, bytes.
const KEY: u64 = 600_000;
const M: u64 = 1_000_000;
/// The pump's passes: 60 a second in motion, and `IDLE_KEEPALIVE` at rest.
const MOVING: u64 = 16;
const RESTING: u64 = 60;

/// The step of `steps` that holds at `ms`.
fn at_ms(steps: &[(u64, u64)], ms: u64) -> u64 {
    let step = steps.iter().rev().find(|&&(from, _)| from <= ms);
    step.map_or(0, |&(_, v)| v)
}

/// What a path does, each from a time on, ms.
#[derive(Clone, Default)]
struct Path {
    /// Bits a second, and the round trip, ms.
    bps: Vec<(u64, u64)>,
    rtt: Vec<(u64, u64)>,
    /// The queue stands at the bottleneck, so an acknowledgement waits for it
    /// too. Else the sender's window keeps it at home, as losses do.
    standing: bool,
    /// The window starts at four packets and grows by what is acknowledged
    /// while more waits, as slow start does. Else it never binds.
    opens: bool,
}

fn path(bps: u64, rtt: u64) -> Path {
    Path {
        bps: vec![(0, bps)],
        rtt: vec![(0, rtt)],
        ..Path::default()
    }
}

/// A session on a path: the pump's hand-offs and looks.
struct Session {
    fit: SettleFit,
    path: Path,
    t0: Instant,
    ms: u64,
    handed: f64,
    /// What had left the bottleneck at each ms.
    left: Vec<f64>,
    acked: f64,
    /// When each hand-off's last byte was handed: (all handed by then, ms).
    marks: VecDeque<(f64, u64)>,
    delay: Option<u64>,
    window: f64,
    went: u32,
    withheld: u32,
}

impl Session {
    /// Connects: the opening key frame, and rest until it is there.
    fn connect(path: Path) -> Self {
        let mut s = Self {
            fit: SettleFit::default(),
            window: if path.opens { 4_800.0 } else { 1e9 },
            path,
            t0: Instant::now(),
            ms: 0,
            handed: 0.0,
            left: vec![0.0],
            acked: 0.0,
            marks: VecDeque::new(),
            delay: None,
            went: 0,
            withheld: 0,
        };
        s.key(KEY);
        s.rest(6_000);
        s
    }

    fn now(&self) -> Instant {
        self.t0 + Duration::from_millis(self.ms)
    }

    fn look(&self) -> Look {
        Look {
            acked: self.acked as u64,
            out: (self.handed - self.acked).round() as u64,
            delay: self.delay.map(Duration::from_millis),
            packet: 1_160,
            window: self.window as u64,
        }
    }

    /// `ms` pass, with the pump's look every `pass`.
    fn run(&mut self, ms: u64, pass: u64) {
        for _ in 0..ms {
            self.ms += 1;
            let rtt = at_ms(&self.path.rtt, self.ms);
            let rate = at_ms(&self.path.bps, self.ms) as f64 / 8_000.0;
            let before = self.left[self.left.len() - 1];
            let room = (self.window - (before - self.acked)).max(0.0);
            let waits = self.handed - before;
            self.left.push(before + waits.min(rate).min(room));
            let back = usize::try_from(self.ms.saturating_sub(rtt)).unwrap();
            let acked = self.acked.max(self.left[back]);
            if self.path.opens && waits > room {
                self.window += acked - self.acked;
            }
            self.acked = acked;
            while let Some(&(all, at)) = self.marks.front()
                && all <= self.acked + 0.5
            {
                self.marks.pop_front();
                self.delay = Some(if self.path.standing {
                    self.ms - at
                } else {
                    rtt
                });
            }
            if self.delay.is_none() && self.acked > 0.0 {
                self.delay = Some(rtt);
            }
            if self.ms.is_multiple_of(pass) {
                self.fit.look(self.now(), self.look());
            }
        }
    }

    fn hand(&mut self, len: u64) {
        self.handed += len as f64;
        self.marks.push_back((self.handed, self.ms));
        self.fit.handed(self.now(), len, self.look());
    }

    /// A key frame that goes whatever the rule says.
    fn key(&mut self, len: u64) {
        self.hand(len);
        self.fit.key();
    }

    /// The screen moves for `ms`, a frame of `len` bytes a pass, but none
    /// while 300 KB wait, which is where the pump's gate shuts.
    fn scroll(&mut self, ms: u64, len: u64) {
        for _ in 0..ms / MOVING {
            if self.handed - self.acked < 300_000.0 {
                self.hand(len);
            }
            self.run(MOVING, MOVING);
        }
    }

    /// The burst ended: the pump asks.
    fn settle(&mut self) {
        self.run(RESTING, RESTING);
        if self.fit.withholds(self.now()) {
            self.withheld += 1;
        } else {
            self.went += 1;
            self.key(KEY);
        }
    }

    fn rest(&mut self, ms: u64) {
        for _ in 0..ms / RESTING {
            self.hand(200);
            self.run(RESTING, RESTING);
        }
    }

    /// `n` scrolls that end, a settle key frame's least gap apart.
    fn scrolls(&mut self, n: u32, len: u64) {
        for _ in 0..n {
            self.scroll(1_500, len);
            self.settle();
            self.rest(5_000);
        }
    }

    fn settles(&self) -> (u32, u32) {
        (self.went, self.withheld)
    }
}

/// A path that takes a second and more for a key frame never carries a settle
/// key frame, the first of the session included: the opening key frame showed
/// what one costs. With losses that keep the window small, with a queue that
/// stands, and at the rate where one is just past the bound (600 KB in
/// 240 ms).
#[test]
fn a_thin_direct_path_carries_no_settle_key_frame_from_the_first_on() {
    let standing = Path {
        standing: true,
        ..path(4 * M, 20)
    };
    for (name, p) in [
        ("4 Mbit/s", path(4 * M, 12)),
        ("4 Mbit/s, a standing queue", standing),
        ("20 Mbit/s", path(20 * M, 12)),
    ] {
        let mut s = Session::connect(p);
        s.scrolls(30, 6_000);
        assert_eq!(s.settles(), (0, 30), "{name}");
    }
}

/// A path that carries a key frame inside the bound keeps every one: a LAN, a
/// line that takes 96 ms for it, and long fast ones, whose round trip is not
/// the key frame's doing and whose window has yet to open under the session's
/// first.
#[test]
fn a_fast_direct_path_sends_every_settle_key_frame() {
    let opens = |bps, rtt| Path {
        opens: true,
        ..path(bps, rtt)
    };
    for (name, p) in [
        ("a LAN", path(300 * M, 1)),
        ("50 Mbit/s", path(50 * M, 12)),
        ("a LAN whose window opens", opens(300 * M, 2)),
        ("40 ms away", opens(100 * M, 40)),
        ("200 ms away", opens(300 * M, 200)),
    ] {
        for len in [2_000, 20_000] {
            let mut s = Session::connect(p.clone());
            s.scrolls(30, len);
            assert_eq!(s.settles(), (30, 0), "{name}, frames of {len}");
        }
    }
}

/// The path stops for 400 ms under a scroll's ordinary frames, a LAN's
/// hiccup: they are far lighter than a key frame and say nothing about one.
#[test]
fn a_stall_under_ordinary_frames_withholds_nothing() {
    let mut p = path(300 * M, 2);
    p.bps = (0..30)
        .flat_map(|i| [(i * 6_560, 300 * M), (i * 6_560 + 6_700, 0)])
        .flat_map(|(at, bps)| [(at, bps), (at + 400, 300 * M)])
        .collect();
    p.bps.sort_by_key(|&(at, bps)| (at, std::cmp::Reverse(bps)));
    let mut s = Session::connect(p);
    s.scrolls(25, 3_000);
    assert_eq!(s.settles(), (25, 0));
}

/// The path stops for 400 ms under a key frame. It reads as slow while it
/// stands, and no more once the rest of that key frame has gone through.
#[test]
fn a_stall_under_a_key_frame_is_forgotten_when_the_path_goes_on() {
    let mut p = path(300 * M, 2);
    p.bps = vec![(0, 300 * M), (6_001, 0), (6_400, 300 * M)];
    let mut s = Session::connect(p);
    s.key(KEY);
    s.rest(240);
    assert!(s.fit.withholds(s.now()));
    s.rest(5_000);
    s.scrolls(3, 6_000);
    assert_eq!(s.settles(), (3, 0));
}

/// A fast path that turns thin under a scroll: what the scroll piles up shows
/// it, so the settle key frame at its end is withheld already.
#[test]
fn a_path_that_turns_thin_withholds_the_very_next_one() {
    let mut p = path(300 * M, 12);
    p.bps.push((40_000, 3 * M));
    let mut s = Session::connect(p);
    while s.ms < 40_000 {
        s.scrolls(1, 30_000);
    }
    let (went, _) = s.settles();
    assert!(went >= 5, "{went}");
    s.scrolls(5, 30_000);
    assert_eq!(s.settles(), (went, 5));
}

/// A path that gets better lets go: at the next heavy frame, and with none, a
/// settle key frame goes [`HOLD`] after the last slow load. It arrives in
/// time, so every later one goes too.
#[test]
fn a_path_that_gets_better_lets_go() {
    let mut p = path(4 * M, 12);
    p.bps.push((60_000, 300 * M));
    let mut s = Session::connect(p.clone());
    while s.ms < 60_000 {
        s.scrolls(1, 6_000);
    }
    assert_eq!(s.settles().0, 0);
    let held = s.settles().1;
    s.hand(KEY / 2);
    s.scrolls(5, 6_000);
    assert_eq!(s.settles(), (5, held), "a heavy frame showed it");

    let mut s = Session::connect(p);
    while s.settles().0 == 0 {
        s.scrolls(1, 2_000);
        assert!(s.ms < 330_000, "still withheld at {} s", s.ms / 1_000);
    }
    assert!(s.ms > 290_000, "let go at {} s", s.ms / 1_000);
    let held = s.settles().1;
    s.scrolls(5, 2_000);
    assert_eq!(s.settles(), (6, held), "with nothing heavy, after the hold");
}

/// Where the path stays thin and nothing heavy ever says so, one settle key
/// frame goes in five minutes, and says it.
#[test]
fn a_thin_path_that_nothing_loads_is_tried_once_in_five_minutes() {
    let mut s = Session::connect(path(4 * M, 12));
    while s.ms < 1_000_000 {
        s.scrolls(1, 1_000);
    }
    assert_eq!(s.settles().0, 3, "{:?}", s.settles());
}

/// While the rule holds, a key frame that is needed goes and is timed as any:
/// a viewer's ask on a thin path keeps the rule. A lock screen's small one
/// arrives in 40 ms there and does not lift it.
#[test]
fn a_needed_key_frame_goes_and_a_small_one_lifts_nothing() {
    let mut s = Session::connect(path(4 * M, 12));
    s.scrolls(1, 6_000);
    s.rest(200_000);
    s.key(KEY);
    s.rest(200_000);
    s.scrolls(1, 6_000);
    assert_eq!(s.settles(), (0, 2), "400 s after the first, 200 s after it");
    for _ in 0..3 {
        s.key(20_000);
        s.rest(2_000);
        s.scrolls(1, 1_000);
    }
    assert_eq!(s.settles(), (0, 5));
}

/// A VPN that reroutes makes the path longer, not thinner. For as long as the
/// old least delay stands it reads as slow, and then no more.
#[test]
fn a_longer_path_is_read_as_slow_for_two_minutes_at_most() {
    let mut p = path(300 * M, 20);
    p.rtt.push((30_000, 220));
    let mut s = Session::connect(p);
    while s.ms < 30_000 {
        s.scrolls(1, 6_000);
    }
    let (went, _) = s.settles();
    while s.ms < 30_000 + 120_000 {
        s.hand(KEY / 2);
        s.scrolls(1, 6_000);
    }
    let held = s.settles().1;
    assert!(went > 0 && held > 0, "{went}, {held}");
    let went = s.settles().0;
    s.hand(KEY / 2);
    s.scrolls(5, 6_000);
    assert_eq!(s.settles(), (went + 5, held));
}

/// Another path carries the session: the slow one's verdict goes, and what a
/// key frame weighs stays, so a scroll can say what the new one is like.
#[test]
fn another_path_starts_over_with_the_weight_it_knows() {
    let mut s = Session::connect(path(4 * M, 12));
    assert!(s.fit.withholds(s.now()));
    s.fit.moved();
    assert!(!s.fit.withholds(s.now()));
    s.scroll(3_000, 30_000);
    assert!(s.fit.withholds(s.now()), "the scroll showed it");
}

/// A key frame the send task dropped (an encoder rebuilt under it) never
/// reaches the acknowledged count. With nothing out it is over, not slow.
#[test]
fn a_dropped_frame_is_no_slow_load() {
    let t = Instant::now();
    let after = |ms| t + Duration::from_millis(ms);
    let look = |out| Look {
        acked: 0,
        out,
        delay: Some(Duration::from_millis(2)),
        packet: 1_160,
        window: 100_000,
    };
    let mut fit = SettleFit::default();
    fit.handed(t, KEY, look(KEY));
    fit.key();
    assert_eq!(fit.look(after(16), look(0)), None);
    assert_eq!(fit.look(after(900), look(0)), None);
    assert!(!fit.withholds(after(900)));
    // The same with its bytes still out is slow.
    fit.handed(after(1_000), KEY, look(KEY));
    fit.key();
    let turned = fit.look(after(1_200), look(KEY));
    assert!(turned.is_some_and(|t| t.withheld && t.key_bytes == KEY));
}

/// A load lighter than a key frame says "slow" only by its own time and "fast"
/// only for a whole one: half a key frame in 100 ms says neither, before and
/// after. In 70 ms it says a whole one fits.
#[test]
fn half_a_key_frame_says_only_what_it_shows() {
    let t = Instant::now();
    let after = |ms| t + Duration::from_millis(ms);
    let look = |acked, out| Look {
        acked,
        out,
        delay: Some(Duration::ZERO),
        packet: 1_160,
        window: 100_000,
    };
    let mut fit = SettleFit::default();
    fit.handed(t, KEY, look(0, KEY));
    fit.key();
    fit.look(after(16), look(KEY, 0));
    let half = |fit: &mut SettleFit, from: u64, took: u64| {
        fit.handed(after(from), KEY / 2, look(0, KEY / 2));
        fit.look(after(from + took - 1), look(0, KEY / 2));
        fit.look(after(from + took), look(KEY / 2, 0));
        fit.withholds(after(from + took))
    };
    assert!(!half(&mut fit, 1_000, 100), "a fast path's");
    assert!(half(&mut fit, 2_000, 160), "slow by itself");
    assert!(half(&mut fit, 3_000, 100), "a whole one would take 200 ms");
    assert!(!half(&mut fit, 4_000, 70), "a whole one takes 140 ms");
}

/// No delay was ever measured: nothing to judge by, however long it takes.
#[test]
fn before_a_first_delay_nothing_is_slow() {
    let t = Instant::now();
    let look = Look {
        acked: 0,
        out: KEY,
        delay: None,
        packet: 1_160,
        window: 4_800,
    };
    let mut fit = SettleFit::default();
    fit.handed(t, KEY, look);
    fit.key();
    assert_eq!(fit.look(t + Duration::from_millis(200), look), None);
}

/// Each of the ways back to the old code watches nothing: a settle key frame
/// goes on every direct path, and the pump's bytes are not counted.
/// `ROOMLERD_PATH_MODEL=off` turns the sampler off, and
/// `rc_media_legacy=settle_fit` sends the session back.
#[test]
fn both_switches_give_the_old_code_back() {
    use crate::media_delivery::DeliverySampler;
    use crate::media_paths::{MediaPaths, parse, resolve};
    let new = MediaPaths::default();
    let legacy = resolve(&parse(Some("settle_fit")), &parse(None));
    assert!(DeliverySampler::new(true).on_paths(&new).settle.is_some());
    for (name, mut s) in [
        ("path_model=off", DeliverySampler::new(false).on_paths(&new)),
        ("legacy", DeliverySampler::new(true).on_paths(&legacy)),
    ] {
        assert!(s.settle.is_none(), "{name}");
        s.on_handed(8_000);
        s.note_key_frame();
        let count = format!("{:?}", s.pump_count());
        assert_eq!(count, "PumpCount(None)", "{name}");
        assert!(!s.holds_settle(false, true), "{name}");
        assert!(s.holds_settle(true, true), "{name}: FR-10's stays");
    }
}

/// On a constrained path FR-10's switch alone answers: `relay_idr_thrift=0`
/// is what it was, whatever the path has shown. On a direct one, that switch
/// says nothing.
#[test]
fn a_relay_keeps_its_own_switch() {
    use crate::media_delivery::DeliverySampler;
    let mut s = DeliverySampler::new(true).on_paths(&crate::media_paths::MediaPaths::default());
    let ask = |s: &DeliverySampler| {
        [(true, true), (true, false), (false, true), (false, false)]
            .map(|(constrained, thrift)| s.holds_settle(constrained, thrift))
    };
    assert_eq!(ask(&s), [true, false, false, false], "nothing measured");
    s.settle.as_mut().unwrap().fit.slow_at = Some(Instant::now());
    assert_eq!(ask(&s), [true, false, true, true], "a thin path");
}

/// The budget's count and this watch's are one: a frame handed counts once,
/// and the send task releases it from the count both read.
#[test]
fn with_a_budget_the_pumps_bytes_are_counted_once() {
    use crate::media_delivery::DeliverySampler;
    let new = crate::media_paths::MediaPaths::default();
    for s in [
        DeliverySampler::new(true),
        DeliverySampler::new(true).with_budget(),
    ] {
        let mut s = s.on_paths(&new);
        let count = s.pump_count();
        s.on_handed(8_000);
        let unsent = |s: &DeliverySampler| s.settle.as_ref().unwrap().pump.now();
        assert_eq!(unsent(&s), 8_000);
        drop(count.unsent(8_000));
        assert_eq!(unsent(&s), 0);
    }
}

/// The question is asked where a motion burst has ended and nowhere else, in
/// each of the four frame loops, so no key frame that is needed can be held by
/// it: a viewer's ask, a follower's join, the lock screen, the backstop and a
/// resync each have a way of their own. Proved on the loops' text, since the
/// loops need a capture and an encoder.
#[test]
fn only_the_settle_key_frame_asks() {
    for (name, text, asks) in [
        ("peer.rs", include_str!("../peer.rs"), 2),
        (
            "encode_stage_ffmpeg.rs",
            include_str!("../peer/encode_stage_ffmpeg.rs"),
            1,
        ),
        ("vp9_stage.rs", include_str!("../peer/vp9_stage.rs"), 1),
        (
            "encode_stage.rs",
            include_str!("../peer/encode_stage.rs"),
            0,
        ),
    ] {
        let flat = text.split_whitespace().collect::<String>();
        assert_eq!(flat.matches(".holds_settle(").count(), asks, "{name}");
        let ended = flat.split("should_fire_on_settle(").skip(1);
        let mut asked = 0;
        for after in ended {
            // The next thing the loop does with an ended burst is to ask.
            let block = after.split_once('{').unwrap().1;
            assert!(
                block.starts_with("ifdelivery.holds_settle(constrained")
                    || block.starts_with("ifst.delivery.holds_settle(st.constrained,"),
                "{name}: {}",
                &block[..80]
            );
            asked += 1;
        }
        assert_eq!(asked, asks, "{name}");
    }
}

/// The field's ten minutes (#5465, 2026-12-29, 15:35 to 15:45): each heartbeat
/// window with a key frame, a settle key frame or a wait of 20 ms and more, as
/// (session, second, KB handed, longest wait for SCTP to take a frame, ms,
/// what: a settle key frame, another key frame, or none).
#[rustfmt::skip]
const FIELD: &[(u8, u64, u64, u64, char)] = &[
    (1, 0, 897, 101, 'S'), (1, 10, 534, 0, 'S'), (2, 16, 1217, 250, 'S'), (2, 23, 533, 344, '_'),
    (2, 29, 980, 763, 'S'), (2, 33, 424, 190, 'S'), (2, 35, 1124, 838, '_'),
    (2, 37, 740, 224, '_'), (2, 39, 459, 1398, '_'), (2, 41, 757, 1572, 'S'),
    (2, 46, 1061, 1624, 'S'), (2, 48, 514, 415, '_'), (2, 95, 597, 488, 'S'),
    (2, 111, 613, 394, 'S'), (2, 126, 575, 1074, 'S'), (2, 136, 555, 980, 'S'),
    (2, 148, 590, 620, 'S'), (2, 176, 501, 207, 'S'), (2, 178, 441, 21, '_'),
    (2, 189, 501, 0, 'S'), (3, 201, 542, 811, 'K'), (3, 206, 640, 2661, 'S'),
    (3, 208, 602, 1174, '_'), (3, 211, 1186, 1340, 'S'), (3, 213, 707, 750, '_'),
    (3, 215, 134, 73, '_'), (3, 218, 492, 2316, 'S'), (3, 220, 116, 112, '_'),
    (3, 222, 60, 0, 'S'), (3, 224, 522, 1147, '_'), (3, 230, 526, 1143, 'S'),
    (3, 233, 770, 934, '_'), (3, 238, 949, 3814, 'S'), (3, 240, 355, 1862, '_'),
    (3, 242, 221, 49, 'S'), (3, 248, 121, 306, '_'), (3, 250, 307, 204, 'S'),
    (3, 254, 240, 0, 'S'), (3, 261, 164, 0, 'S'), (3, 267, 211, 0, 'S'), (3, 285, 267, 0, 'S'),
    (3, 293, 271, 0, 'S'), (3, 297, 258, 570, 'S'), (3, 328, 555, 148, 'S'),
    (3, 336, 289, 0, 'S'), (3, 338, 270, 221, '_'), (3, 340, 358, 0, 'S'), (3, 348, 406, 0, 'S'),
    (3, 356, 316, 0, 'S'), (3, 362, 409, 0, 'S'), (3, 371, 314, 1184, 'S'),
    (3, 373, 232, 306, '_'), (3, 377, 365, 0, 'S'), (3, 379, 297, 34, '_'),
    (4, 386, 493, 655, 'K'), (4, 389, 637, 944, 'S'), (4, 393, 959, 604, '_'),
    (4, 395, 914, 1275, 'S'), (4, 399, 964, 154, '_'), (4, 401, 692, 274, 'S'),
    (4, 405, 1286, 148, '_'), (4, 407, 693, 674, 'S'), (4, 418, 585, 850, 'S'),
    (5, 422, 502, 362, 'K'), (5, 425, 647, 778, 'S'), (5, 461, 768, 613, 'S'),
    (5, 466, 648, 688, 'S'), (5, 481, 670, 1089, 'S'), (5, 483, 271, 37, '_'),
    (5, 485, 780, 814, 'S'), (5, 487, 153, 48, '_'), (5, 494, 700, 1167, 'S'),
    (5, 498, 686, 921, 'S'), (5, 500, 143, 29, '_'), (5, 506, 655, 1208, 'S'),
    (5, 512, 218, 0, 'S'), (5, 518, 332, 0, 'S'), (5, 525, 320, 0, 'S'), (5, 531, 328, 0, 'S'),
    (5, 535, 308, 0, 'S'), (5, 543, 318, 0, 'S'), (5, 551, 347, 0, 'S'), (5, 557, 350, 0, 'S'),
    (5, 563, 319, 0, 'S'), (5, 567, 324, 0, 'S'), (5, 571, 160, 573, '_'),
    (5, 573, 361, 121, '_'), (5, 575, 478, 53, 'S'), (5, 579, 450, 0, 'S'), (5, 585, 402, 0, 'S'),
    (5, 592, 437, 44, 'S'), (5, 594, 260, 30, '_'), (5, 598, 420, 0, 'S'),
];

/// What the rule makes of them. A window is one load that took longer than its
/// longest wait. That wait leaves out what SCTP had taken in, 128 KiB and the
/// window, so a short one does not say the load was fast. A withheld key
/// frame's window is not fed: it would not have been.
/// 61 of the 64 settle key frames are withheld, and with them every one of the
/// 27 waits over 300 ms that had one. Of the three that go, two are of a
/// session that was open before the ten minutes began, and one went in the
/// window another session opened in.
#[test]
fn the_fields_settle_key_frames_that_held_the_picture_are_withheld() {
    let t0 = Instant::now();
    let mut fits: Vec<(u8, SettleFit)> = Vec::new();
    let (mut went, mut withheld) = (Vec::new(), 0);
    let (mut long, mut long_withheld) = (0, 0);
    for &(session, sec, kb, wait, what) in FIELD {
        if fits.last().is_none_or(|(s, _)| *s != session) {
            fits.push((session, SettleFit::default()));
        }
        let fit = &mut fits.last_mut().unwrap().1;
        let end = t0 + Duration::from_secs(sec + 10);
        let holds = what == 'S' && fit.withholds(end);
        if what == 'S' {
            long += u32::from(wait >= 300);
            if holds {
                withheld += 1;
                long_withheld += u32::from(wait >= 300);
                continue;
            }
            went.push((session, sec, wait));
        }
        let look = |acked, out| Look {
            acked,
            out,
            delay: Some(Duration::from_millis(12)),
            packet: 1_160,
            window: 48_000,
        };
        let bytes = kb * 1024;
        let start = end - Duration::from_millis(wait + 12);
        fit.handed(start, bytes, look(0, bytes));
        if what != '_' {
            fit.key();
        }
        fit.look(end, look(0, bytes));
        fit.timed = None;
    }
    assert_eq!((went.len(), withheld), (3, 61), "{went:?}");
    assert_eq!((long, long_withheld), (27, 27));
}
