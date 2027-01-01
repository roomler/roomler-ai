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
    /// What a settle key frame weighs, bytes. The opening one is [`KEY`].
    settled: u64,
    t0: Instant,
    ms: u64,
    handed: f64,
    /// What had left the bottleneck at each ms.
    left: Vec<f64>,
    acked: f64,
    /// When each hand-off's last byte was handed: (all handed by then, ms).
    marks: VecDeque<(f64, u64)>,
    /// The gauges' latest delay, and the least since the sampler's last take,
    /// one each two seconds.
    delay: Option<u64>,
    least: Option<u64>,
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
            settled: KEY,
            t0: Instant::now(),
            ms: 0,
            handed: 0.0,
            left: vec![0.0],
            acked: 0.0,
            marks: VecDeque::new(),
            delay: None,
            least: None,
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
            latest: self.delay.map(Duration::from_millis),
            least: self.least.map(Duration::from_millis),
            packet: 1_160,
            window: self.window as u64,
            ssthresh: 4_700_000,
            limit: 0,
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
            if self.ms.is_multiple_of(2_000) {
                self.least = None;
            }
            while let Some(&(all, at)) = self.marks.front()
                && all <= self.acked + 0.5
            {
                self.marks.pop_front();
                self.heard(if self.path.standing {
                    self.ms - at
                } else {
                    rtt
                });
            }
            if self.delay.is_none() && self.acked > 0.0 {
                self.heard(rtt);
            }
            if self.ms.is_multiple_of(pass) {
                self.fit.look(self.now(), self.look());
            }
        }
    }

    /// An acknowledgement took `delay` ms.
    fn heard(&mut self, delay: u64) {
        self.delay = Some(delay);
        self.least = Some(self.least.map_or(delay, |l| l.min(delay)));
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
            self.key(self.settled);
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

/// A path that takes a second and more for a key frame carries a settle key
/// frame ever more rarely, and not the session's first: the opening key frame
/// showed what one costs. With losses that keep the window small, with a queue
/// that stands, at the rate where one is just past the bound (600 KB in 240 ms),
/// and with key frames far lighter than the opening one, as an encoder's are
/// that follow its rate: each is timed itself.
#[test]
fn a_thin_direct_path_carries_a_settle_key_frame_ever_more_rarely() {
    let standing = Path {
        standing: true,
        ..path(4 * M, 20)
    };
    for (name, p, settled) in [
        ("4 Mbit/s", path(4 * M, 12), KEY),
        ("4 Mbit/s, a standing queue", standing, KEY),
        ("20 Mbit/s", path(20 * M, 12), KEY),
        ("4 Mbit/s, lighter ones", path(4 * M, 12), KEY / 3),
        ("4 Mbit/s, light ones", path(4 * M, 12), KEY / 4),
    ] {
        let mut s = Session::connect(p);
        s.settled = settled;
        let mut at = Vec::new();
        while s.ms < 1_800_000 {
            let went = s.went;
            s.scrolls(1, 6_000);
            if s.went > went {
                at.push(s.ms / 1_000);
            }
        }
        println!("{name}: {:?} (went, withheld), at {at:?} s", s.settles());
        assert_eq!(s.settles().0, 8, "{name}: {at:?}");
        let gaps: Vec<_> = at.windows(2).map(|w| w[1] - w[0]).collect();
        for (gap, hold) in gaps.iter().zip([40, 80, 160, 300, 300, 300, 300]) {
            assert!((hold..hold + 9).contains(gap), "{name}: {gaps:?}");
        }
        assert!((20..34).contains(&at[0]), "{name}: {at:?}");
    }
}

/// One stall on a fast path, wherever under a key frame it falls, withholds
/// for [`HOLD_FIRST`] and no more: the next settle key frame shows the path
/// carries it.
#[test]
fn a_stall_under_a_key_frame_withholds_for_twenty_seconds_at_most() {
    let mut stuck = 0;
    for (bps, rtt) in [(50 * M, 12), (100 * M, 3), (300 * M, 2)] {
        let lasts = KEY * 8_000 / bps + rtt;
        for stall in [100, 200, 400, 1_000] {
            for off in (1..lasts).step_by((lasts / 10).max(1) as usize) {
                let at = 6_000 + off;
                let mut p = path(bps, rtt);
                p.bps = vec![(0, bps), (at, 0), (at + stall, bps)];
                let mut s = Session::connect(p);
                s.key(KEY);
                s.rest(1_500);
                stuck += u32::from(s.fit.withholds(s.now()));
                while s.ms < 6_000 + stall + 20_000 {
                    s.scrolls(1, 3_000);
                }
                let held = s.withheld;
                assert!(held <= 4, "{bps} {rtt} {stall} {off}: {held}");
                s.scrolls(10, 3_000);
                assert_eq!(s.withheld, held, "{bps} {rtt} {stall} {off}");
            }
        }
    }
    assert!(stuck > 40, "the case is there: {stuck}");
}

/// Each load that proves the path slow again after the last one's time is up
/// speaks twice as long, to five minutes. A slow one before it is up moves the
/// end and no more, and a load that shows a key frame fits starts over.
#[test]
fn the_hold_grows_while_the_path_stays_slow_and_starts_over_at_a_fast_load() {
    let t = Instant::now();
    let after = |s: f64| t + Duration::from_secs_f64(s);
    let mut fit = SettleFit::default();
    let load = |fit: &mut SettleFit, at: f64, took: f64| {
        let look = |acked, out| Look {
            acked,
            out,
            latest: Some(Duration::ZERO),
            packet: 1_160,
            window: 100_000,
            ..Look::default()
        };
        fit.handed(after(at), KEY, look(0, KEY));
        fit.key();
        fit.look(after(at + took), look(0, KEY));
        fit.look(after(at + took), look(KEY, 0));
    };
    let mut at = 0.0;
    for hold in [20.0, 40.0, 80.0, 160.0, 300.0, 300.0] {
        load(&mut fit, at, 1.0);
        assert!(fit.withholds(after(at + 1.0)));
        // One more, half way: the same hold, from there on.
        load(&mut fit, at + hold / 2.0, 1.0);
        let end = at + hold / 2.0 + 1.0 + hold;
        assert!(fit.withholds(after(end - 0.1)), "{hold}");
        assert!(!fit.withholds(after(end)), "{hold}");
        at = end;
    }
    load(&mut fit, at, 0.1);
    assert!(!fit.withholds(after(at + 0.1)));
    load(&mut fit, at + 1.0, 1.0);
    assert!(fit.withholds(after(at + 21.9)));
    assert!(!fit.withholds(after(at + 22.0)), "from the start again");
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

/// A path that gets better lets go: at the next heavy frame, and with none, at
/// the settle key frame that goes when the last slow load's time is up. It
/// arrives in time, so every later one goes too.
#[test]
fn a_path_that_gets_better_lets_go() {
    let mut p = path(4 * M, 12);
    p.bps.push((75_000, 300 * M));
    let mut s = Session::connect(p.clone());
    while s.ms < 75_000 {
        s.scrolls(1, 6_000);
    }
    let (went, held) = s.settles();
    assert!(s.fit.withholds(s.now()), "{went} {held}");
    s.hand(KEY / 2);
    s.scrolls(5, 6_000);
    assert_eq!(s.settles(), (went + 5, held), "a heavy frame showed it");

    let mut s = Session::connect(p);
    while s.ms < 75_000 || s.fit.withholds(s.now()) {
        s.scrolls(1, 2_000);
        assert!(s.ms < 170_000, "still withheld at {} s", s.ms / 1_000);
    }
    let (went, held) = s.settles();
    s.scrolls(30, 2_000);
    assert_eq!(s.settles(), (went + 30, held), "with nothing heavy");
}

/// While the rule holds, a key frame that is needed goes and is timed as any:
/// a viewer's ask on a thin path keeps the rule. A lock screen's small one
/// arrives in 40 ms there and does not lift it, nor does a black screen's of
/// two packets, which is there as soon as it is looked for.
#[test]
fn a_needed_key_frame_goes_and_a_small_one_lifts_nothing() {
    let mut s = Session::connect(path(4 * M, 12));
    s.scrolls(1, 6_000);
    s.rest(100_000);
    assert!(!s.fit.withholds(s.now()), "the opening one's time is up");
    s.key(KEY);
    s.rest(22_000);
    s.settle();
    assert_eq!(s.settles(), (0, 2), "22 s after it, the second slow one");
    for small in [20_000, 2_000, 2_000] {
        s.key(small);
        s.rest(1_200);
        s.settle();
    }
    assert_eq!(s.settles(), (0, 5));
}

/// A VPN that reroutes makes the path longer, not thinner. It reads as slow
/// until the old least delay is forgotten and the hold of the last word is up:
/// under three minutes, and then no more.
#[test]
fn a_longer_path_is_read_as_slow_for_three_minutes_at_most() {
    for more in [160, 200] {
        let mut p = path(300 * M, 20);
        p.rtt.push((30_000, 20 + more));
        let mut s = Session::connect(p);
        while s.ms < 30_000 {
            s.scrolls(1, 6_000);
        }
        assert_eq!(s.withheld, 0);
        while s.ms < 30_000 + 180_000 {
            s.scrolls(1, 6_000);
        }
        let (went, held) = s.settles();
        println!("{more} ms longer: {:?} (went, withheld)", s.settles());
        assert!(held > 0, "the case is there");
        s.scrolls(100, 6_000);
        assert_eq!(s.settles(), (went + 100, held), "{more} ms longer");
    }
}

/// Another pair, 180 ms longer than the old one. The gauges still hold the old
/// pair's delays until the next acknowledgement and the sampler's next take.
/// They were seen on the old pair, so they are not the new one's.
#[test]
fn another_pair_is_not_judged_by_the_old_pairs_delay() {
    let mut p = path(300 * M, 5);
    p.rtt.push((31_000, 185));
    let mut s = Session::connect(p);
    while s.ms < 31_000 {
        s.scrolls(1, 6_000);
    }
    s.delay = Some(5);
    s.least = Some(5);
    s.fit.look(s.now(), s.look());
    s.fit.moved();
    s.fit.look(s.now(), s.look());
    let went = s.went;
    s.scrolls(60, 6_000);
    assert_eq!(s.settles(), (went + 60, 0));
}

/// What the window's growth is worth, on traces of (ms, acknowledged, window,
/// slow start's end) from one key frame's hand-off on, after a look at what the
/// window was before it. A window that opens for the first time took one delay
/// a doubling, which no later key frame pays. One the association had before
/// costs each key frame after a loss the same: a cut taken back (#5424), and
/// the way back up from T3-rtx's one packet. And past slow start's end the
/// window creeps by a packet a round trip.
#[test]
fn only_a_window_that_opens_for_the_first_time_is_not_the_paths_doing() {
    const PEER: u64 = 4_700_000;
    /// (ms, acknowledged, window, slow start's end).
    type Step = (u64, u64, u64, u64);
    let doubling = |rtt: u64, from: u64, to: u64, end: u64| -> Vec<Step> {
        let mut steps = vec![(0, 0, from, end)];
        let (mut window, mut acked) = (from, 0);
        while acked < KEY {
            let ms = rtt * steps.len() as u64;
            acked = KEY.min(acked + window);
            window = to.min(window * 2);
            steps.push((ms, acked, window, end));
        }
        steps
    };
    let leap = |rtt: u64, ms: u64| -> Vec<Step> {
        vec![
            (0, 0, 12_000, 12_000),
            (rtt, 12_000, 12_000, 12_000),
            (rtt + 2, 24_000, 190_000, PEER),
            (ms, KEY, 190_000, PEER),
        ]
    };
    for (name, rtt, before, steps, slow) in [
        ("opens", 14, 4_752, doubling(14, 4_752, PEER, PEER), false),
        ("opens", 60, 4_752, doubling(60, 4_752, PEER, PEER), false),
        ("opens", 200, 4_752, doubling(200, 4_752, PEER, PEER), false),
        ("a cut taken back", 14, 190_000, leap(14, 230), true),
        ("a cut taken back", 60, 190_000, leap(60, 440), true),
        ("a cut taken back", 100, 190_000, leap(100, 640), true),
        (
            "after T3-rtx",
            60,
            190_000,
            doubling(60, 1_188, 95_000, 95_000),
            true,
        ),
        (
            "after T3-rtx",
            100,
            190_000,
            doubling(100, 1_188, 95_000, 95_000),
            true,
        ),
        (
            "creeps",
            100,
            100_000,
            vec![
                (0, 0, 100_000, 0),
                (100, 100_000, 101_188, 0),
                (260, KEY, 101_188, 0),
            ],
            true,
        ),
    ] {
        let t = Instant::now();
        let after = |ms| t + Duration::from_millis(ms + 1_000);
        // No two delays are the same to the microsecond.
        let look = |ms, acked, window, ssthresh| Look {
            acked,
            out: KEY - acked,
            latest: Some(Duration::from_micros(rtt * 1_000 + ms)),
            least: None,
            packet: 1_160,
            window,
            ssthresh,
            limit: 0,
        };
        // Another pair before the key frame leaves the window as it was.
        for moved in [false, true] {
            let mut fit = SettleFit::default();
            fit.look(t, look(1_000, 0, before, PEER));
            if moved {
                fit.moved();
            }
            let (_, _, window, end) = steps[0];
            fit.handed(after(0), KEY, look(0, 0, window, end));
            fit.key();
            for ms in (0..=steps.last().unwrap().0).step_by(2) {
                let step = steps.iter().rev().find(|s| s.0 <= ms).unwrap();
                fit.look(after(ms), look(ms, step.1, step.2, step.3));
            }
            let took = steps.last().unwrap().0;
            let withheld = fit.withholds(after(took));
            assert_eq!(withheld, slow, "{name}, {rtt} ms, {moved}: {took} ms");
        }
    }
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

/// What was under way when the pair changed was handed to the old one. Its
/// bytes go again on the new one after a timeout, and that wait is not the new
/// one's: the load says nothing.
#[test]
fn what_was_under_way_at_a_change_of_pair_says_nothing() {
    let mut s = Session::connect(path(300 * M, 2));
    s.path.bps = vec![(0, 0)];
    s.key(KEY);
    s.run(MOVING, MOVING);
    s.fit.moved();
    // The new pair's first acknowledgement.
    s.heard(3);
    s.run(1_000, MOVING);
    assert!(!s.fit.withholds(s.now()));
}

/// Another association starts with nothing of the old one's but the weight. The
/// verdict goes. Its window opens for the first time, whatever the old one's had
/// grown to. Its least delay is its own, on a longer path. And its first delay
/// counts, though it is the very one seen last: without it nothing is judged.
#[test]
fn another_association_has_its_own_window_and_delays() {
    let ms = Duration::from_millis;
    let t = Instant::now();
    let look = |delay, acked, window| Look {
        acked,
        out: KEY - acked,
        latest: Some(ms(delay)),
        packet: 1_160,
        window,
        ssthresh: 4_700_000,
        ..Look::default()
    };
    for (name, delay, window, took, slow) in [
        ("its window opens", 20, 128 * 4_752, 300, false),
        ("it is longer", 120, 4_752, 260, false),
        ("its delay is the old one's", 20, 4_752, 200, true),
    ] {
        let mut fit = SettleFit::default();
        fit.handed(t, KEY, look(20, 0, 1_000_000));
        fit.key();
        fit.look(t + ms(60), look(20, KEY, 1_000_000));
        fit.slow = Some((t, HOLD_MOST));
        fit.restarted();
        let at = t + ms(10_000);
        fit.handed(at, KEY, look(delay, 0, 4_752));
        fit.key();
        fit.look(at + ms(took), look(delay, KEY / 2, window));
        assert_eq!(fit.withholds(at + ms(took)), slow, "{name}");
    }
}

/// The least delay is over the last one to two minutes: the older one counts
/// until a whole minute has gone without it.
#[test]
fn the_least_delay_is_kept_for_one_to_two_minutes() {
    let t = Instant::now();
    let mut least = Least::default();
    let mut then = |sec, ms| {
        least.note(t + Duration::from_secs(sec), Duration::from_millis(ms));
        least.get().unwrap().as_millis()
    };
    assert_eq!([then(0, 10), then(61, 50), then(119, 60)], [10; 3]);
    assert_eq!(then(122, 70), 50);
}

/// A key frame the send task dropped (an encoder rebuilt under it) never
/// reaches the acknowledged count. It is no slow load, and no fast one either:
/// it lifts nothing.
#[test]
fn a_dropped_frame_says_nothing() {
    let t = Instant::now();
    let after = |ms| t + Duration::from_millis(ms);
    let look = |acked, out| Look {
        acked,
        out,
        latest: Some(Duration::from_millis(2)),
        packet: 1_160,
        window: 100_000,
        ..Look::default()
    };
    let mut fit = SettleFit::default();
    let key = |fit: &mut SettleFit, ms, counted| {
        fit.handed(after(ms), KEY, look(0, counted));
        fit.key();
    };
    for (left, first) in [(0, 16), (200, 16), (0, 900), (200, 900)] {
        key(&mut fit, 0, KEY);
        assert_eq!(fit.look(after(first), look(0, left)), None);
        assert_eq!(fit.look(after(first + 16), look(0, left)), None);
        assert!(fit.timed.is_none(), "{left} left, {first} ms");
        assert!(!fit.withholds(after(916)), "{left} left, {first} ms");
    }
    // The same with its bytes still out is slow, and one dropped after it,
    // whole or behind another frame, lifts nothing.
    key(&mut fit, 2_000, KEY);
    let turned = fit.look(after(2_200), look(0, KEY));
    assert!(turned.is_some_and(|t| t.withheld && t.key_bytes == KEY));
    for left in [0, 3_000] {
        key(&mut fit, 3_000, KEY);
        assert_eq!(fit.look(after(3_004), look(0, left)), None);
        assert_eq!(fit.look(after(3_020), look(0, left)), None);
        assert!(fit.timed.is_none(), "{left} left");
        assert!(fit.withholds(after(3_020)), "{left} left");
    }
}

/// The encoder that was rebuilt under a dropped frame hands its own key frame
/// 300 ms later, before the pump looks again. Its bytes do not stand in for the
/// lost ones: it is timed from its own hand-off, and is there in 60 ms.
#[test]
fn a_dropped_frame_is_not_read_in_the_next_ones_bytes() {
    let t = Instant::now();
    let after = |ms| t + Duration::from_millis(ms);
    let look = |acked, out| Look {
        acked,
        out,
        latest: Some(Duration::from_millis(2)),
        packet: 1_160,
        window: 100_000,
        ..Look::default()
    };
    let mut fit = SettleFit::default();
    fit.handed(t, KEY, look(0, KEY));
    fit.key();
    assert_eq!(fit.look(after(16), look(0, 0)), None);
    fit.handed(after(300), KEY, look(0, KEY));
    fit.key();
    assert_eq!(fit.timed.map(|l| l.at), Some(after(300)));
    assert_eq!(fit.look(after(330), look(KEY / 2, KEY / 2)), None);
    assert_eq!(fit.look(after(360), look(KEY, 0)), None);
    assert!(fit.timed.is_none() && !fit.withholds(after(360)));
}

/// SCTP takes a burst off its pending count chunk by chunk, and adds it to the
/// count in flight when the last one has gone. A look in between misses up to a
/// window's bytes, and the next one finds them. Whichever look that is, and
/// with a letter handed right after it, the key frame keeps its verdict: slow
/// where it takes 400 ms, and fast, which lets go, where it takes 100.
#[test]
fn a_look_that_misses_a_burst_loses_no_verdict() {
    const LETTER: u64 = 200;
    let t = Instant::now();
    let after = |ms| t + Duration::from_millis(ms);
    for (took, missed, letter) in [
        (400, CHUNK + 1, false),
        (400, 94_000, false),
        (400, 94_000, true),
        (100, CHUNK + 1, false),
        (100, 94_000, false),
        (100, 94_000, true),
    ] {
        for torn in (16..took).step_by(16) {
            let look = |ms: u64, behind| {
                let acked = KEY * ms.min(took) / took;
                Look {
                    acked,
                    out: KEY - acked + behind,
                    latest: Some(Duration::from_millis(2)),
                    packet: 1_160,
                    window: 100_000,
                    ..Look::default()
                }
            };
            let mut fit = SettleFit {
                slow: (took == 100).then_some((t, HOLD_MOST)),
                ..SettleFit::default()
            };
            fit.handed(t, KEY, look(0, 0));
            fit.key();
            let mut behind = 0;
            for ms in (16..took + 32).step_by(16) {
                let mut seen = look(ms, behind);
                if ms == torn {
                    seen.out = seen.out.saturating_sub(missed);
                }
                fit.look(after(ms), seen);
                if ms == torn && letter {
                    behind = LETTER;
                    fit.handed(after(ms), LETTER, look(ms, behind));
                }
            }
            let holds = fit.withholds(after(took + 32));
            assert_eq!(holds, took == 400, "{took} {missed} {letter} {torn}");
        }
    }
}

/// The send task starts on a frame as it is queued, so at the hand-off a chunk
/// of it may be counted twice, with SCTP and with the send task still. The load
/// ends with the bytes that are there, and says what it says without that: slow
/// while they are under way too long, and fast once they arrived in time.
#[test]
fn a_chunk_counted_twice_at_the_hand_off_changes_no_verdict() {
    let t = Instant::now();
    let after = |ms| t + Duration::from_millis(ms);
    let look = |acked, out| Look {
        acked,
        out,
        latest: Some(Duration::from_millis(2)),
        packet: 1_160,
        window: 100_000,
        ..Look::default()
    };
    for twice in [0, 9_000, CHUNK] {
        let mut fit = SettleFit::default();
        fit.handed(t, KEY, look(0, KEY + twice));
        fit.key();
        assert_eq!(fit.look(after(16), look(10_000, KEY - 10_000)), None);
        let slow = fit.look(after(200), look(KEY / 2, KEY / 2));
        assert!(slow.is_some_and(|t| t.withheld), "{twice}: {slow:?}");
        // The next arrives in 60 ms, with a letter behind it.
        fit.handed(after(1_000), KEY, look(KEY, KEY + twice));
        fit.key();
        assert_eq!(fit.look(after(1_016), look(KEY, KEY)), None);
        let fast = fit.look(after(1_060), look(2 * KEY, 200));
        assert!(fast.is_some_and(|t| !t.withheld), "{twice}: {fast:?}");
    }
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
        latest: Some(Duration::ZERO),
        packet: 1_160,
        window: 100_000,
        ..Look::default()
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

/// A key frame handed while another load is timed does not start the watch over.
/// A thin path that is asked for one every 100 ms would never be judged.
#[test]
fn a_key_frame_behind_another_does_not_start_the_watch_over() {
    let t = Instant::now();
    let mut fit = SettleFit::default();
    for n in 0..4 {
        let at = t + Duration::from_millis(100 * n);
        let look = Look {
            out: KEY * (n + 1),
            latest: Some(Duration::from_millis(12)),
            packet: 1_160,
            window: 48_000,
            ..Look::default()
        };
        fit.look(
            at,
            Look {
                out: KEY * n,
                ..look
            },
        );
        fit.handed(at, KEY, look);
        fit.key();
    }
    assert!(fit.withholds(t + Duration::from_millis(300)));
}

/// A session limited by loss (#5485) is judged by its rate before a key frame
/// goes: 600 KB at 2.5 Mbit/s take 1.9 s, and at 40 Mbit/s 120 ms. It is asked
/// while the limit runs and no longer, and moves no hold.
#[test]
fn a_limit_withholds_what_its_rate_does_not_carry() {
    let t = Instant::now();
    let look = |acked, limit| Look {
        acked,
        out: KEY - acked,
        latest: Some(Duration::from_millis(12)),
        packet: 1_160,
        window: 100_000,
        limit,
        ..Look::default()
    };
    let mut fit = SettleFit::default();
    assert_eq!(fit.look(t, look(0, 2_500_000)), None);
    assert!(!fit.withholds(t), "no key frame has gone");
    fit.handed(t, KEY, look(0, 0));
    fit.key();
    let at = t + Duration::from_millis(100);
    fit.look(at, look(KEY, 0));
    for (limit, holds) in [(0, false), (2_500_000, true), (40_000_000, false)] {
        assert_eq!(fit.look(at, look(KEY, limit)), None, "nothing turned");
        assert_eq!(fit.withholds(at), holds, "{limit}");
        assert!(fit.slow.is_none());
    }
}

/// No delay was ever measured: nothing to judge by, however long it takes.
#[test]
fn before_a_first_delay_nothing_is_slow() {
    let t = Instant::now();
    let look = Look {
        acked: 0,
        out: KEY,
        packet: 1_160,
        window: 4_800,
        ..Look::default()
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
    s.settle.as_mut().unwrap().fit.slow = Some((Instant::now(), HOLD_FIRST));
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

/// Another candidate pair carries the session: the pumps' five-second re-check
/// hands it to the sampler, and the old pair's verdict goes. A first pair, the
/// same again and none read are no change.
#[test]
fn a_new_pair_lets_go() {
    use crate::encode::governor::{GovernorFlags, RateGovernor};
    use crate::media_delivery::DeliverySampler;
    use webrtc::ice_transport::ice_candidate::RTCIceCandidate;
    use webrtc::ice_transport::ice_candidate_pair::RTCIceCandidatePair;
    let pair = |port| {
        let end = |port| RTCIceCandidate {
            address: "192.0.2.10".to_owned(),
            port,
            ..RTCIceCandidate::default()
        };
        Some(RTCIceCandidatePair::new(end(port), end(3_478)))
    };
    let mut governor = RateGovernor::new(60, 2, GovernorFlags::default(), 0, None, Instant::now());
    let mut s = DeliverySampler::new(true).on_paths(&crate::media_paths::MediaPaths::default());
    s.settle.as_mut().unwrap().fit.slow = Some((Instant::now(), HOLD_MOST));
    for same in [pair(50_000), pair(50_000), None] {
        s.on_pair(same, &mut governor);
        assert!(s.holds_settle(false, true));
    }
    s.on_pair(pair(50_001), &mut governor);
    assert!(!s.holds_settle(false, true));
}

/// A source's code without its line comments and white space, so a test on its
/// text does not depend on how it is laid out.
fn code(text: &str) -> String {
    text.lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .flat_map(str::split_whitespace)
        .collect()
}

/// The code of one of `peer.rs`'s two data-channel pumps.
fn pump_code(pump: &str) -> String {
    let text = include_str!("../peer.rs").replace("\r\n", "\n");
    let at = text.find(&format!("async fn {pump}(")).expect(pump);
    let body = &text[at..];
    code(&body[..body.find("\n}\n").expect("its end")])
}

const PUMPS: [&str; 2] = ["media_pump_vp9_444_dc", "media_pump_ffmpeg_dc"];

/// Both pumps build their sampler for the session's media paths, which is what
/// turns the watch on, and neither builds another. What else they ask of it as
/// they build it is not this test's. Proved on their text.
#[test]
fn both_pumps_turn_it_on() {
    for pump in PUMPS {
        let body = pump_code(pump);
        let built =
            "letmutdelivery=crate::media_delivery::DeliverySampler::for_paths(&media_paths)";
        assert_eq!(body.matches(built).count(), 1, "{pump}");
        assert_eq!(body.matches("DeliverySampler::").count(), 1, "{pump}");
    }
}

/// The pumps tell the rule of each frame the send channel took, and that it is
/// a key frame, where that is so; without either it never withholds, in
/// silence. The encode stage does it through its controller. Proved on the
/// text, since the pumps need a capture and an encoder.
#[test]
fn the_pumps_tell_the_rule_of_each_frame_handed() {
    for pump in PUMPS {
        let body = pump_code(pump);
        let sends: Vec<_> = body.split("matchsend_tx.try_send(").skip(1).collect();
        assert_eq!(sends.len(), 1, "{pump}");
        let taken = sends[0].split_once("Ok(())=>{").expect(pump).1;
        let taken = taken.split_once("Err(").expect(pump).0;
        let (any, key) = taken.split_once(".is_keyframe{").expect(pump);
        assert!(any.contains("delivery.on_handed(wire_len"), "{pump}: {any}");
        let told = key.split('}').next().unwrap();
        assert!(told.contains("delivery.note_key_frame()"), "{pump}: {key}");
    }
    let controller = code(include_str!("../encode/controller.rs"));
    let told = "path.on_handed(ev.handedasu64,ev.key_handed)";
    assert_eq!(controller.matches(told).count(), 1);
    let stage = code(include_str!("../peer/encode_stage.rs"));
    let told = stage.split("fnon_handed(&mutself,handed:u64,key:bool){");
    let told: Vec<_> = told.skip(1).collect();
    assert_eq!(told.len(), 1);
    let told = told[0].split("fn").next().unwrap();
    assert!(told.contains("self.d.on_handed(handed)"), "{told}");
    assert!(told.contains("ifkey{self.d.note_key_frame()"), "{told}");
}

/// A frame handed while the association could not be read is no load, and none
/// before it stands in for it: its key frame's weight is not known.
#[test]
fn a_frame_handed_unseen_is_not_the_one_before_it() {
    let mut watch = SettleWatch::new(Arc::default());
    watch.fit.handed(Instant::now(), 8_000, Look::default());
    watch.handed(Instant::now(), KEY, true);
    watch.key();
    assert!(watch.fit.keys.is_empty() && watch.fit.timed.is_none());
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
/// window, so a short one does not say the load was fast, and here it says
/// nothing: what goes is the most that would. A withheld key frame's window is
/// not fed: it would not have been.
/// 49 of the 64 settle key frames are withheld, and with them 21 of the 27
/// waits over 300 ms that had one. The five sessions are minutes old, where the
/// hold is still short.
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
            latest: Some(Duration::from_millis(12)),
            packet: 1_160,
            window: 48_000,
            ..Look::default()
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
    assert_eq!((went.len(), withheld), (15, 49), "{went:?}");
    assert_eq!((long, long_withheld), (27, 21));
}
