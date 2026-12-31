// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5466 — the rules one at a time, and the arcs: a person's screen through the
//! real [`RateGovernor`], a send task and SCTP's queue of 128 KiB onto a path
//! that carries so much and loses nothing, on a clock the test turns.

use std::collections::VecDeque;
use std::time::Duration;

use super::*;
use crate::encode::area_min_bitrate_bps;
use crate::encode::governor::{GateSkip, GovernorFlags, RateGovernor};
use crate::encode::rate_profile as rp;

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The gate shuts on what waits behind the frame being written, once that one
/// has waited too.
#[test]
fn what_waits_behind_the_frame_on_the_wire_shuts_the_gate() {
    let t0 = Instant::now();
    let w = Waiting::default();
    let frame = w.writing(30_000, t0);
    assert!(
        !w.shuts(50_000, 16_384, 150, t0 + ms(149)),
        "not for 150 ms"
    );
    assert!(w.shuts(50_000, 16_384, 150, t0 + ms(150)));
    assert!(!w.shuts(50_000, 20_001, 150, t0 + ms(150)), "less waits");
    // SCTP took it, or its send task gave it up: no frame waits before those.
    drop(frame);
    assert!(!w.shuts(20_000, 16_384, 150, t0 + ms(900)));
}

/// One picture alone never shuts the gate, however large and however long it
/// takes: FR-74 P1's fault was one text frame of 47 KB that did.
#[test]
fn the_frame_that_is_leaving_never_shuts_the_gate() {
    let t0 = Instant::now();
    let w = Waiting::default();
    let _frame = w.writing(300_000, t0);
    assert!(!w.shuts(300_000, 16_384, 150, t0 + ms(2_000)));
    assert_eq!(
        w.take_window().ms,
        2_000,
        "but it is told how long it waited"
    );
}

/// The pump's gate never waits for the send task: it keeps its last answer.
#[test]
fn the_gate_keeps_its_answer_while_the_send_task_holds_the_frame() {
    let t0 = Instant::now();
    let w = Waiting::default();
    let _frame = w.writing(1_000, t0);
    for shut in [true, false] {
        let budget = if shut { 16_384 } else { usize::MAX };
        assert_eq!(w.shuts(21_000, budget, 150, t0 + ms(200)), shut);
        let _held = held(&w.writing);
        assert_eq!(w.shuts(21_000, 16_384, 150, t0 + ms(200)), shut);
    }
}

/// What the heartbeat says: the budget in force, how often the gate shut and
/// the longest wait, and whether the path is on at all.
#[test]
fn the_heartbeat_tells_which_rule_was_in_force() {
    let t0 = Instant::now();
    let w = Waiting::default();
    assert_eq!(word(Some(&w)), "none:0x:0ms", "no rate measured");
    let _frame = w.writing(1_000, t0);
    for (ledger, at) in [(31_000, 100), (31_000, 180), (31_000, 412), (1_000, 412)] {
        w.shuts(ledger, 22_500, 150, t0 + ms(at));
    }
    w.shuts(31_000, 22_500, 150, t0 + ms(412));
    assert_eq!(word(Some(&w)), "22500B:2x:412ms");
    assert_eq!(word(Some(&w)), "22500B:0x:0ms", "the window is taken");
    assert_eq!(word(None), "off");
}

/// 150 ms at the lower of the two rates, 16 KiB at least, and no bound without
/// a reading: it can only lower what the plan's budgets let wait.
#[test]
fn the_budget_is_time_at_the_rate_the_path_carries() {
    let of = rp::carried_queue_bytes;
    assert_eq!(of(64_000_000, Some(1_200_000), 150), 22_500);
    assert_eq!(of(64_000_000, Some(4_000_000), 150), 75_000);
    // #5485's limit by loss is in the ceiling: the lower one wins.
    assert_eq!(of(1_700_000, Some(4_000_000), 150), 31_875);
    assert_eq!(of(4_000_000, Some(1_700_000), 150), 31_875);
    assert_eq!(of(64_000_000, Some(200_000), 150), 16_384);
    assert_eq!(of(64_000_000, None, 150), usize::MAX);
    assert_eq!(of(0, Some(1_200_000), 150), usize::MAX);
    assert_eq!(of(64_000_000, Some(1_200_000), 0), usize::MAX);
}

/// The rules of `queue_time` an arc runs with: none, the floor alone, and both.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rules {
    Off,
    Floor,
    On,
}

/// SCTP's queue of what is not sent (`PENDING_QUEUE_BYTES`).
const SCTP_HOLDS: usize = 128 * 1024;
const DESKTOP: (u32, u32) = (2560, 1600);
const CEILING: u32 = 64_000_000;
const DEPTH: usize = 6;

/// One arc: what the viewer saw of it, and what the controller did.
#[derive(Default, PartialEq, Debug)]
struct Seen {
    /// ms from each change to the first frame with it at the viewer, with the
    /// second it was made in.
    ages: Vec<(u64, u64)>,
    /// The target at each second, and how often it fell.
    target: Vec<u32>,
    cuts: usize,
    /// The gate's edges by [`Waiting`], bytes sent, and the floor at the end.
    shut: u32,
    bytes: usize,
    floor: Option<u32>,
}

impl Seen {
    /// The age, ms, that `pct` of the changes from second `from` on had at most.
    fn age(&self, from: u64, pct: usize) -> u64 {
        let of = self.ages.iter().filter(|a| a.0 >= from).map(|a| a.1);
        let mut of: Vec<u64> = of.collect();
        of.sort_unstable();
        of[(of.len() - 1) * pct / 100]
    }

    fn three(&self, from: u64) -> [u64; 3] {
        [50, 90, 99].map(|pct| self.age(from, pct))
    }
}

/// The frame the send task is writing: when it was handed over and when its
/// write began, and what is left of it.
struct Sending<'a> {
    k: u64,
    len: usize,
    at: Instant,
    began: Instant,
    rest: usize,
    _guard: Option<Writing<'a>>,
}

/// What a path carries at a millisecond, bits a second, and the rate loss limits
/// SCTP to then (#5485), 0 for none.
type Way = (u64, u64);

fn steady(bps: u64) -> impl Fn(u64) -> Way {
    move |_| (bps, 0)
}

/// `from` until second `at`, then `to`.
fn step(from: u64, at: u64, to: u64) -> impl Fn(u64) -> Way {
    move |t| (if t < at * 1_000 { from } else { to }, 0)
}

/// `screen` says what frame `k` of 30 a second changes, bytes, for `secs` on
/// the path `way` tells; as the pump on a direct session or on a relay.
fn arc(
    way: impl Fn(u64) -> Way,
    secs: u64,
    rules: Rules,
    relayed: bool,
    screen: impl Fn(u64) -> usize,
) -> Seen {
    let t0 = Instant::now();
    let flags = GovernorFlags {
        queue_time: rules != Rules::Off,
        ..GovernorFlags::default()
    };
    let mut g = RateGovernor::new(30, DEPTH, flags, 0, None, t0);
    let sink = g.goodput_sink();
    let w = (rules == Rules::On).then(Waiting::default);
    let floor = area_min_bitrate_bps(DESKTOP.0, DESKTOP.1, relayed);
    let plan = if relayed { 12_000_000 } else { CEILING };

    // Handed over and not begun, `(frame, len, at)`, and the one being written.
    let mut channel: VecDeque<(u64, usize, Instant)> = VecDeque::new();
    let mut writing: Option<Sending<'_>> = None;
    // In SCTP: all it ever took and sent, each frame's mark, and when each frame
    // was at the viewer.
    let (mut written, mut sent) = (0_u64, 0_u64);
    let mut marks: VecDeque<(u64, u64)> = VecDeque::new();
    let mut came: Vec<(u64, u64)> = Vec::new();
    let (mut carried, mut ledger, mut wait_ema, mut waits) = (0.0_f64, 0, 0.0_f64, Vec::new());
    let mut changes: Vec<(u64, u64)> = Vec::new();
    let (mut owed, mut encoded_at, mut out) = (0, 0, Seen::default());
    let mut last = 0;
    for t in 0..secs * 1_000 {
        let now = t0 + ms(t);
        // The wire.
        let (bps, limit) = way(t);
        let bps = if limit > 0 { bps.min(limit) } else { bps };
        g.note_send_limit(limit, now);
        let queued = written - sent;
        carried = if queued > 0 {
            carried + bps as f64 / 8e3
        } else {
            0.0
        };
        let left = (carried as u64).min(queued);
        carried -= left as f64;
        sent += left;
        while marks.front().is_some_and(|m| m.0 <= sent) {
            came.push((marks.pop_front().unwrap().1, t + 7));
        }
        // The send task.
        loop {
            if writing.is_none() {
                writing = channel.pop_front().map(|(k, len, at)| Sending {
                    k,
                    len,
                    at,
                    began: now,
                    rest: len,
                    _guard: w.as_ref().map(|w| w.writing(len, at)),
                });
            }
            let Some(mut f) = writing.take() else {
                break;
            };
            let part = (SCTP_HOLDS - (written - sent) as usize).min(f.rest);
            written += part as u64;
            f.rest -= part;
            if f.rest > 0 {
                writing = Some(f);
                break;
            }
            ledger -= f.len;
            out.bytes += f.len;
            marks.push_back((written, f.k));
            waits.push((now - f.at).as_secs_f64() * 1e3);
            sink.record_frame(f.len as u64, now - f.began, f.k == 0);
        }
        // The pump.
        let k = t * 30 / 1_000;
        if t > 0 && k == (t - 1) * 30 / 1_000 {
            continue;
        }
        if t % 1_000 < 34 && out.target.len() as u64 == t / 1_000 {
            out.target.push(g.applied_bps());
        }
        let new = screen(k);
        if new > 0 {
            owed = owed.max(new);
            changes.push((k, t));
        }
        let ceiling = g.effective_ceiling(plan, relayed);
        if !waits.is_empty() {
            let avg = waits.iter().sum::<f64>() / waits.len() as f64;
            waits.clear();
            wait_ema = 0.7 * wait_ema + 0.3 * avg;
        }
        let head = writing
            .as_ref()
            .map_or(0.0, |f| (now - f.at).as_secs_f64() * 1e3);
        let gated = if relayed {
            ledger >= rp::constrained_queue_budget_bytes(ceiling)
        } else {
            let carried = g.carried_bps(now, false);
            rp::direct_gate_trips(
                ledger,
                rp::direct_queue_budget_bytes_at(ceiling, 150),
                rp::direct_queue_hard_budget_bytes_at(ceiling, 100, 150),
                head.max(wait_ema),
                150,
            ) || w
                .as_ref()
                .is_some_and(|w| w.shuts_at(ledger, ceiling, carried, 150, now))
        };
        if channel.len() >= DEPTH || gated {
            g.on_gate_skip(GateSkip::Backpressure(now));
            continue;
        }
        g.tick_viewer_window(now, 30, || 0, || 0, || 0, relayed, |o| o, out.bytes as u64);
        if owed == 0 {
            continue;
        }
        g.pre_encode_tick(ceiling, floor, relayed, DEPTH - channel.len(), now);
        out.cuts += usize::from(g.applied_bps() < last);
        last = g.applied_bps();
        let span = (t - encoded_at).min(1_000);
        encoded_at = t;
        let len = owed.min((u64::from(last) * span / 8_000) as usize).max(16);
        channel.push_back((k, len, now));
        ledger += len;
        owed = 0;
    }
    for (k, at) in changes {
        let first = came.iter().filter(|c| c.0 >= k).map(|c| c.1).min();
        out.ages.extend(first.map(|came| (at / 1_000, came - at)));
    }
    out.shut = w.as_ref().map_or(0, |w| w.take_window().shut);
    out.floor = g.relieved_floor_bps();
    out
}

/// 4 s of typing, 2 s of a scroll of 40 KB a frame, 4 s of reading.
fn person(k: u64) -> usize {
    match (k % 300, k % 5) {
        (0..120, 0) => 1_400,
        (120..180, _) => 40_000,
        (180..300, _) if k.is_multiple_of(15) => 200,
        _ => 0,
    }
}

/// #5466 — on a direct path that carries less than the floor and loses nothing, a
/// change is at the viewer in a time a person can work with from the first
/// reading on; without `queue_time` it waits behind a full queue. One that
/// carries more is no worse for it.
#[test]
fn a_slow_direct_path_keeps_its_queue_short() {
    let both = |bps| [Rules::Off, Rules::On].map(|r| arc(steady(bps), 60, r, false, person));
    let [off, on] = both(1_200_000);
    println!("1.2: {:?} for {:?}", on.three(10), off.three(10));
    assert!(on.age(10, 99) <= 250, "{:?}", on.three(10));
    assert!(off.age(10, 50) >= 600, "{:?}", off.three(10));
    assert!(on.shut > 0 && off.shut == 0);
    let [off, on] = both(4_000_000);
    println!("4: {:?} for {:?}", on.three(0), off.three(0));
    assert!(on.age(0, 90) <= off.age(0, 90) && on.age(10, 99) <= off.age(10, 99));
}

/// A path that falls under the floor is read again, and the target follows. The
/// floor alone brings it there; with the queue in time less is on its way when it
/// falls.
#[test]
fn a_direct_path_that_falls_is_followed() {
    let falls = |rules| arc(step(4_000_000, 30, 1_200_000), 60, rules, false, person);
    let [off, floor, on] = [Rules::Off, Rules::Floor, Rules::On].map(falls);
    let told = [&off, &floor, &on].map(|r| r.three(30));
    println!("4 to 1.2: off, the floor alone, on {told:?}");
    assert!(on.target[45] < 1_500_000, "{:?}", on.target);
    assert!(on.age(30, 99) < floor.age(30, 99), "{told:?}");
    assert!(on.age(40, 90) <= 700, "{:?}", on.three(40));
    assert!(off.age(40, 50) >= 700, "{:?}", off.three(40));
}

/// The floor goes under what a slow direct path carries, as on a relay, and is
/// never raised by it.
#[test]
fn the_floor_of_a_large_desktop_goes_under_a_slow_direct_path() {
    let floor = area_min_bitrate_bps(DESKTOP.0, DESKTOP.1, false);
    assert_eq!(floor, 2_457_600);
    let on = arc(steady(1_200_000), 20, Rules::On, false, person);
    assert!(on.floor.is_some_and(|f| f < 1_200_000), "{:?}", on.floor);
    assert!(on.target.iter().skip(10).all(|&t| t < 1_300_000));
    let off = arc(steady(1_200_000), 20, Rules::Off, false, person);
    assert_eq!(off.floor, None);
    assert!(off.target.iter().skip(10).all(|&t| t >= floor));
    // 4 Mbit/s is over the floor: 85 % of it is no lower.
    assert_eq!(
        arc(steady(4_000_000), 20, Rules::On, false, person).floor,
        None
    );
}

/// FR-74 P1's fault: at 2.5 Mbit/s one text frame of 47 KB cut the target six
/// times. A page of text now and then, typing after it, on a path whose rate is
/// known: at most one cut each.
#[test]
fn one_text_frame_makes_at_most_one_cut() {
    let text = |k: u64| match k {
        0..90 => 40_000,
        _ if k % 300 == 299 => 47_000,
        _ if k.is_multiple_of(4) => 1_400,
        _ => 0,
    };
    let with = |pages: bool| {
        let screen = move |k| {
            if pages || k < 90 {
                text(k)
            } else {
                text(k).min(1_400)
            }
        };
        arc(steady(2_500_000), 50, Rules::On, false, screen)
    };
    let (pages, typing) = (with(true), with(false));
    assert!(pages.target[45] > 1_500_000, "{:?}", pages.target);
    let cuts = pages.cuts.saturating_sub(typing.cuts);
    assert!(cuts <= 4, "{cuts} cuts for 4 pages, {:?}", pages.target);
}

/// A fast path sees nothing of it: no reading, no bound, the same bytes, ages
/// and target.
#[test]
fn a_fast_direct_path_is_as_before() {
    let [off, on] = [Rules::Off, Rules::On].map(|r| arc(steady(50_000_000), 40, r, false, person));
    assert_eq!(on, off);
    assert!(on.target.iter().skip(5).all(|&t| t > 9_000_000), "{on:?}");
}

/// A relayed session takes none of it, on a slow path too.
#[test]
fn a_relayed_session_is_as_before() {
    for bps in [1_200_000, 4_000_000] {
        let [off, on] = [Rules::Off, Rules::On].map(|r| arc(steady(bps), 40, r, true, person));
        assert_eq!(on, off);
    }
}
