// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5484 (FR-148) — a frame's share of the rate, by the time since the last one.
//!
//! A hardware encoder is opened at the session's frame rate and shares its
//! maxrate out by it: at 60, a sixtieth a frame, however far apart the frames
//! come. A desktop session sends about 20 frames a second most of the time, so
//! an encoder that is short of bits spent a third of what the rate controller
//! allowed, and moving text was blurred on a path that carried three times as
//! much.
//!
//! [`FrameShare`] decides, frame by frame, what the encoder is GIVEN: the
//! target over the time since the last frame, where that is more than the share
//! the encoder takes by itself. It never gives less than that share, and it
//! leaves the target alone: every reader of the rate still reads the rung
//! (`current_maxrate_bps`), and only the encoder's own field moves.
//!
//! | The rule | Why |
//! |---|---|
//! | The time is the frame's own gap ([`charge`]), never a mean | a jump from 20 to 60 frames a second is at 60's share on its first frame |
//! | At most [`FRAME_MOST`] of the target | one frame keeps to a time on the path the target stands for |
//! | At most [`FRAME_ENOUGH`] bytes | a frame of that size is not short: a fast session is given today's rate, always |
//! | Less what earlier frames cost beyond their time ([`FrameShare::spent`]) | a key frame, or a frame the encoder overshot, is paid back first |
//! | Only after a frame that was short ([`short`]), and never the first picture of a movement ([`STILL`]) | what a viewer waits for is as large as before |
//! | Never a key frame | its size is the reservoir's, and on a slow path it is the longest wait there is |
//! | The time a gate held the frame back counts for nothing (D51 B4g) | a hold is the path's, and a hold that buys a larger frame is a longer hold |

use std::time::{Duration, Instant};

use super::charge::{Gate, Stamp, charge};

/// The most of the target one frame is given: what a session at 20 frames a
/// second needs to spend all of it. On a path that carries just the target,
/// this is the time such a frame is on the wire. ⚠️ Given is not spent: an
/// encoder that is handed a hard picture overshoots, today as well, and the
/// cells measure by how much (`encode/ffmpeg/encoder/frame_share_cells.rs`).
pub const FRAME_MOST: Duration = Duration::from_millis(50);

/// A frame of this size is not short of bits. At 60 frames a second it is the
/// share of 12 Mbit/s, and of the 4,869 AV1 windows the field sent at 12 Mbit/s
/// and more, 19 held a frame coded at a quantizer of 120 or more; below 3
/// Mbit/s, 820 of 2,657 did.
pub const FRAME_ENOUGH: u64 = 25_000;

/// The most that is held against later frames, at the target: a longer debt is
/// one the path has long carried, or one the rate controller has answered.
const BEHIND_MOST: Duration = Duration::from_millis(250);

/// The rate given moves in halves of the encoder's own, rounded down, so that
/// the jitter of a steady capture does not move it.
const STEPS: u64 = 2;

/// The most the encoder is given, in its own rates: what a frame of
/// [`FRAME_MOST`] is at 60 frames a second.
const LIFT_MOST: u64 = 3;

/// A picture this long after the last one starts a movement: it is what a
/// viewer waits for, so it is no larger than it was. The field's own pictures
/// come about 120 ms apart, with the last one fed again between them.
const STILL: Duration = Duration::from_millis(250);

/// The encoder's reservoir while a frame is given more than its share, as a
/// time of its rung. A frame may be as large as the reservoir holds, whatever
/// its share: with the usual second in it, a page turned in the middle of a
/// scroll was 69 KB on an AV1 NVENC and 61 KB on a HEVC one, and with this 54
/// and 31 KB, against 37 and 39 KB with no lift. A smaller one gained nothing.
pub const RESERVOIR: Duration = Duration::from_millis(100);

/// What the encoder is given for each frame, and what the frames before it
/// cost.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameShare {
    last: Option<Stamp>,
    /// The last picture's own capture time, µs: a frame fed again has it still.
    seen: Option<i64>,
    /// Bits spent beyond what the target has carried since: the queue of a
    /// path that carries just the target.
    behind: u64,
    /// The last frame was short of bits.
    short: bool,
}

/// One frame, as the encoder is about to take it.
#[derive(Clone, Copy, Debug)]
pub struct Ask {
    /// The frame's capture time, µs, and when it is encoded.
    pub pts: i64,
    pub now: Instant,
    /// The time a gate held it back, and the pump's interval.
    pub gate: Gate,
    /// The interval the encoder shares its rate by: a frame at the rate it was
    /// opened at.
    pub interval: Duration,
    /// The rate controller's target, and the rung the encoder runs at.
    pub target_bps: u32,
    pub maxrate_bps: u32,
    /// It will be coded as a key frame.
    pub key: bool,
}

/// What the encoder is told before it takes a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Told {
    /// The rate: `maxrate_bps`, or more.
    pub bps: u32,
    /// Its reservoir: [`RESERVOIR`] of the rung, not the usual second.
    pub tight: bool,
}

impl FrameShare {
    /// What to tell the encoder for this frame.
    pub fn give(&mut self, ask: Ask) -> Told {
        let from = self.last;
        let stamp = charge(from, ask.pts, ask.now, Some(ask.gate));
        self.last = Some(stamp);
        let target = u64::from(ask.target_bps);
        let earned = from.map_or(0, |l| u64::try_from(stamp.pts - l.pts).unwrap_or(0));
        self.behind = self
            .behind
            .min(bits(target, micros(BEHIND_MOST)))
            .saturating_sub(bits(target, earned));
        let still = i64::try_from(STILL.as_micros()).unwrap_or(i64::MAX);
        let starts = self
            .seen
            .is_none_or(|seen| ask.pts.saturating_sub(seen) > still);
        let again = self.seen.is_some_and(|seen| ask.pts <= seen);
        self.seen = self.seen.max(Some(ask.pts));
        let own = Told {
            bps: ask.maxrate_bps,
            tight: false,
        };
        if ask.key || starts {
            return own;
        }
        let maxrate = u64::from(ask.maxrate_bps.max(1));
        let interval = micros(ask.interval).max(1);
        // What the encoder must be told for the frame's time to be its share,
        // in halves of its own.
        let halves = |behind: u64| {
            let worth = bits(target, earned.min(micros(FRAME_MOST)))
                .saturating_sub(behind)
                .min(FRAME_ENOUGH * 8);
            let told = worth.saturating_mul(1_000_000) / interval;
            (told * STEPS / maxrate).clamp(STEPS, STEPS * LIFT_MOST)
        };
        let tight = halves(0) > STEPS;
        if !self.short {
            // The frame after a sharp one is the one an encoder overshoots
            // most. A sharp picture fed again would be spent on to no end.
            let tight = tight && !again;
            return Told { tight, ..own };
        }
        let bps = maxrate * halves(self.behind) / STEPS;
        Told {
            bps: u32::try_from(bps).unwrap_or(ask.maxrate_bps),
            tight,
        }
    }

    /// What the frame cost, and whether it was short: `short` is the encoder's
    /// word where it reports its quantizer ([`short`]).
    pub fn spent(&mut self, bytes: usize, short: bool) {
        self.behind = self.behind.saturating_add(bytes as u64 * 8);
        self.short = short;
    }
}

/// Whether a frame of `bytes` was short of bits, on an encoder whose own share
/// is `share` bytes and which coded it at `qp`. A repeated frame on a still
/// screen costs next to nothing whatever its quantizer says, and is not short.
/// Without a quantizer, only a frame that took most of its share is.
pub fn short(bytes: usize, share: usize, qp: Option<i32>, sharp_qp: i32) -> bool {
    match qp {
        Some(qp) => qp > sharp_qp && bytes >= share / 4,
        None => bytes >= share / 4 * 3,
    }
}

/// The quantizer up to which text reads as sharp, on the scale the encoder
/// reports: 0 to 255 for AV1 and VP9, 0 to 51 for HEVC and H.264.
pub fn sharp_qp(encoder: &str) -> i32 {
    if encoder.starts_with("av1") || encoder.starts_with("vp9") {
        64
    } else {
        26
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// What `bps` carries in `us`.
fn bits(bps: u64, us: u64) -> u64 {
    bps.saturating_mul(us) / 1_000_000
}

#[cfg(test)]
mod tests {
    use super::super::charge::GateClock;
    use super::*;

    const HZ60: Duration = Duration::from_micros(16_666);

    /// A session at `target`, on an encoder at `maxrate` opened at 60. Its
    /// frames cost what they were given, and all of it: a picture that is short.
    struct Session {
        share: FrameShare,
        t0: Instant,
        us: i64,
        pts: i64,
        target: u32,
        maxrate: u32,
        gated: Duration,
        /// The pump's interval, and the encoder's: the rate it was opened at.
        pump: Duration,
        opened: Duration,
        /// A frame costs what it was given, times this, over a hundred.
        costs: u64,
        short: bool,
        /// The last frame's reservoir was the short one.
        tight: bool,
    }

    impl Session {
        fn at(target: u32, maxrate: u32) -> Self {
            let mut s = Session {
                share: FrameShare::default(),
                t0: Instant::now(),
                us: 1_000_000,
                pts: 1_000_000,
                target,
                maxrate,
                gated: Duration::ZERO,
                pump: HZ60,
                opened: HZ60,
                costs: 100,
                short: true,
                tight: false,
            };
            // The first frame, and one after it: the session is in motion.
            s.frame(0);
            s.frame(16_667);
            s
        }

        /// What one frame is given, in the encoder's own rates.
        fn ask(&mut self, key: bool) -> u32 {
            let told = self.share.give(Ask {
                pts: self.pts,
                now: self.t0 + Duration::from_micros(self.us as u64),
                gate: Gate {
                    gated: std::mem::take(&mut self.gated),
                    interval: self.pump,
                },
                interval: self.opened,
                target_bps: self.target,
                maxrate_bps: self.maxrate,
                key,
            });
            let (given, tight) = (told.bps, told.tight);
            self.tight = tight;
            let own = u64::from(given) * micros(self.opened) / 1_000_000 / 8;
            self.share
                .spent((own * self.costs / 100) as usize, self.short);
            given
        }

        /// A new picture `gap` µs after the last encode.
        fn frame(&mut self, gap: i64) -> u32 {
            self.us += gap;
            self.pts = self.us;
            self.ask(false)
        }

        /// The last picture again, `gap` µs after the last encode.
        fn again(&mut self, gap: i64) -> u32 {
            self.us += gap;
            self.ask(false)
        }
    }

    /// Of a second at 20 frames, short of bits, at 2.5 Mbit/s: the encoder's own
    /// share is a third of its rung, and the frame's share is the target's.
    #[test]
    fn twenty_frames_a_second_are_given_what_the_target_carries() {
        let mut s = Session::at(2_500_000, 2_000_000);
        let given: u64 = (0..20).map(|_| u64::from(s.frame(50_000)) / 60).sum();
        let own = 20 * 2_000_000 / 60;
        assert!(own * 100 / 2_500_000 < 27, "the encoder's own: {own}");
        assert!(
            (2_000_000..=2_500_000).contains(&given),
            "of 2,500,000 allowed, given {given}"
        );
    }

    /// The rung may stand above the target or below it (the ladder rounds):
    /// the share is of the target either way.
    #[test]
    fn the_share_is_of_the_target_not_of_the_rung() {
        for (target, rung) in [(2_600_000, 3_000_000), (2_400_000, 2_000_000)] {
            let mut s = Session::at(target, rung);
            let given: u64 = (0..40).map(|_| u64::from(s.frame(50_000)) / 60).sum();
            assert!(
                given <= u64::from(target) * 2 && given * 10 >= u64::from(target) * 2 * 7,
                "{target} at the rung {rung}: {given} in two seconds"
            );
        }
    }

    /// At the frame rate it was opened at, or above it, the encoder keeps its
    /// own share: nothing changes at 60.
    #[test]
    fn sixty_frames_a_second_are_the_encoders_own_share() {
        for gap in [16_667, 15_000, 18_500, 8_333] {
            let mut s = Session::at(2_500_000, 2_000_000);
            for _ in 0..120 {
                assert_eq!(s.frame(gap), 2_000_000, "{gap} µs apart");
            }
        }
    }

    /// The jump: the first frame that comes 17 ms after the last is at 60's
    /// share. A mean over a second would hand the path three times the target
    /// for that second.
    #[test]
    fn a_jump_to_sixty_is_at_sixtys_share_on_its_first_frame() {
        let mut s = Session::at(2_500_000, 2_000_000);
        for _ in 0..40 {
            s.frame(50_000);
        }
        assert_eq!(s.frame(50_000), 6_000_000);
        for i in 0..60 {
            assert_eq!(s.frame(16_667), 2_000_000, "frame {i} after the jump");
        }
        assert_eq!(s.frame(50_000), 6_000_000, "and back at once");
    }

    /// The share is of the target at that moment: a ceiling that falls takes
    /// the next frame with it, on the same rung too, where the encoder's own
    /// rate does not move.
    #[test]
    fn a_target_that_falls_takes_the_next_frame_with_it() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        assert_eq!(s.frame(50_000), 6_000_000);
        s.target = 1_800_000;
        // 50 ms of 1.8 Mbit/s, less what the last frame cost beyond as much.
        assert_eq!(s.frame(50_000), 4_000_000, "the same rung");
        (s.target, s.maxrate) = (1_000_000, 1_000_000);
        assert!(s.frame(50_000) <= 3_000_000, "a rung down");
    }

    /// Over a path that carries just the target, a jump from 20 to 60 finds the
    /// last frame at 20 still on the wire, and nothing more: a queue of less
    /// than one frame's 50 ms, which the frames at 60 do not add to.
    #[test]
    fn a_jump_finds_one_frame_on_the_wire_and_no_queue() {
        let gaps = |n: usize, us: i64| std::iter::repeat_n(us, n);
        let queue = |shared: bool| {
            let mut s = Session::at(2_500_000, 2_000_000);
            let (mut queued, mut most, mut frames) = (0i64, 0i64, 0);
            for us in gaps(40, 50_000)
                .chain(gaps(120, 16_667))
                .chain(gaps(40, 50_000))
            {
                let given = i64::from(s.frame(us));
                let given = if shared { given } else { 2_000_000 };
                queued = (queued - 2_500_000 * us / 1_000_000).max(0);
                most = most.max(queued);
                frames += i64::from(queued > 0);
                queued += given / 60;
            }
            (most * 1000 / 2_500_000, frames)
        };
        assert_eq!(queue(false), (0, 0), "at the encoder's own share");
        let (ms, frames) = queue(true);
        assert!(
            ms <= 33 && frames <= 8,
            "{ms} ms behind, {frames} frames so"
        );
    }

    /// However long the gap, one frame is given [`FRAME_MOST`] of the target:
    /// the time it is on a path that carries the target.
    #[test]
    fn one_frame_is_given_fifty_milliseconds_at_most() {
        for gap in [60_000, 100_000, 200_000] {
            for target in [1_000_000u32, 2_500_000, 4_500_000] {
                let mut s = Session::at(target, target);
                s.frame(50_000);
                let given = u64::from(s.frame(gap)) * 16_667 / 1_000_000;
                let most = u64::from(target) * 50 / 1000;
                assert!(
                    given <= most + most / 1000,
                    "{gap} µs at {target}: {given} of {most}"
                );
            }
        }
    }

    /// The same on an encoder opened at 30, whose own share is 33 ms: three of
    /// them would be 100.
    #[test]
    fn fifty_milliseconds_hold_on_an_encoder_opened_at_thirty() {
        let mut s = Session::at(2_000_000, 2_000_000);
        s.opened = Duration::from_micros(33_333);
        s.frame(33_333);
        s.frame(33_333);
        assert_eq!(s.frame(100_000), 3_000_000, "50 ms of 2 Mbit/s, not 100");
    }

    /// What a share is told as goes by the rate the encoder was opened at,
    /// whatever the pump runs at now.
    #[test]
    fn the_rate_is_told_in_the_encoders_own_interval() {
        let mut s = Session::at(2_000_000, 2_000_000);
        s.pump = Duration::from_micros(33_333);
        s.frame(50_000);
        assert_eq!(s.frame(50_000), 6_000_000);
    }

    /// A fast session is given today's rate, always: at 12 Mbit/s a frame at the
    /// encoder's own share is [`FRAME_ENOUGH`].
    #[test]
    fn a_fast_session_is_given_its_rung_and_nothing_more() {
        for bps in [12_000_000u32, 16_000_000, 25_000_000, 60_000_000] {
            let mut s = Session::at(bps, bps);
            for gap in [16_667, 33_333, 50_000, 120_000] {
                assert_eq!(s.frame(gap), bps, "{gap} µs at {bps}");
            }
        }
        let mut s = Session::at(8_000_000, 8_000_000);
        assert_eq!(s.frame(50_000), 12_000_000, "between: up to 25 KB");
    }

    /// Only a frame after a short one: a picture that is sharp already is
    /// given nothing more, and neither is the first frame after it.
    #[test]
    fn a_frame_after_a_sharp_one_is_not_given_more() {
        let mut s = Session::at(2_500_000, 2_000_000);
        assert_eq!(s.frame(50_000), 6_000_000);
        s.short = false;
        s.frame(50_000);
        assert_eq!(s.frame(50_000), 2_000_000);
        s.short = true;
        s.frame(50_000);
        assert_eq!(s.frame(50_000), 6_000_000);
    }

    /// The first new picture after a still one is as large as it was: it is
    /// what a viewer waits for, and it has the encoder's reservoir. Within a
    /// movement (the field's pictures come 120 ms apart, fed again between) a
    /// new picture is given its share.
    #[test]
    fn a_movements_first_picture_keeps_the_encoders_own_share() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        for _ in 0..5 {
            assert_eq!(s.again(60_000), 6_000_000, "fed again, and still short");
        }
        assert_eq!(s.frame(60_000), 2_000_000, "360 ms since the last picture");
        s.again(60_000);
        assert_eq!(s.frame(60_000), 6_000_000, "120 ms since the last picture");
    }

    /// Inside a movement a frame with more time than the encoder's share has the
    /// short reservoir, given more or not: the frame after a sharp one is the
    /// one an encoder overshoots most. A key frame, a movement's first picture
    /// and every frame at 60 have the usual second.
    #[test]
    fn the_reservoir_is_short_inside_a_slow_movement() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        s.short = false;
        s.frame(50_000);
        assert_eq!(
            (s.frame(50_000), s.tight),
            (2_000_000, true),
            "after a sharp one"
        );
        s.again(60_000);
        assert!(!s.tight, "a sharp one, fed again");
        s.frame(16_666);
        assert!(!s.tight, "at 60");
        s.frame(50_000);
        s.us += 50_000;
        s.pts = s.us;
        s.ask(true);
        assert!(!s.tight, "a key frame");
        s.frame(300_000);
        assert!(!s.tight, "a movement's first picture");
    }

    /// A movement of 60 a second on a path slower than the target, 40 s of it:
    /// SCTP holds 128 KB, and the pump waits at the channel's lock, after its
    /// encode, until the frame before is in it. The frames a second of the
    /// second half, with the rule or at the encoder's own share.
    fn frames_a_second(target: u32, rung: u32, path: f64, share: bool) -> f64 {
        const SCTP: f64 = 131_072.0 * 8.0;
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let (mut rule, mut clock) = (FrameShare::default(), GateClock::default());
        let (mut now, mut queued, mut drained, mut sent) = (1.0f64, 0.0f64, 1.0f64, 0.0f64);
        let mut frames = 0;
        while now < 41.0 {
            now = now.max((now * 60.0).ceil() / 60.0) + 1e-6;
            clock.passed(at(now));
            let told = rule.give(Ask {
                pts: (now * 1e6) as i64,
                now: at(now),
                gate: Gate {
                    gated: clock.take(),
                    interval: HZ60,
                },
                interval: HZ60,
                target_bps: target,
                maxrate_bps: rung,
                key: false,
            });
            let bits = f64::from(if share { told.bps } else { rung }) / 60.0;
            rule.spent((bits / 8.0) as usize, true);
            let waited = (sent - now).max(0.0);
            // The pump's clock is not told of this wait.
            now += waited;
            queued = (queued - (now - drained) * path).max(0.0);
            drained = now;
            sent = now + ((queued + bits - SCTP) / path).max(0.0);
            queued += bits;
            frames += u32::from(now > 21.0);
        }
        f64::from(frames) / 20.0
    }

    /// The network's own wait buys no larger frame: a fast movement keeps the
    /// frame rate it has at the encoder's own share.
    #[test]
    fn a_path_slower_than_the_target_keeps_its_frame_rate() {
        for (target, rung, path) in [
            (2_500_000, 2_000_000, 1.5e6),
            (2_500_000, 2_000_000, 1.0e6),
            (3_000_000, 3_000_000, 2.4e6),
            (4_400_000, 4_500_000, 2.64e6),
        ] {
            let own = frames_a_second(target, rung, path, false);
            let share = frames_a_second(target, rung, path, true);
            assert!(share >= own - 1.0, "{target} over {path}: {own} -> {share}");
        }
    }

    /// A key frame is never given more, however long the gap before it.
    #[test]
    fn a_key_frame_keeps_the_encoders_own_share() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        s.us += 50_000;
        s.pts = s.us;
        assert_eq!(s.ask(true), 2_000_000);
    }

    /// What a frame cost beyond its time is paid back before the next is given
    /// more: after a frame of 100 ms, two frames' worth are held back.
    #[test]
    fn a_large_frame_is_paid_back_first() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        s.share.spent(31_250, true);
        let given: Vec<u32> = (0..6).map(|_| s.frame(50_000)).collect();
        assert_eq!(given[0], 2_000_000, "{given:?}");
        assert!(given.windows(2).all(|w| w[1] >= w[0]), "{given:?}");
        assert_eq!(given[5], 6_000_000, "{given:?}");
    }

    /// And a debt has an end: a frame of a second is not paid back for one.
    #[test]
    fn a_debt_ends_after_a_quarter_second_of_the_target() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        s.share.spent(312_500, true);
        let given: Vec<u32> = (0..10).map(|_| s.frame(50_000)).collect();
        assert_eq!(given[0], 2_000_000, "{given:?}");
        assert_eq!(given[9], 6_000_000, "{given:?}");
    }

    /// An encoder that spends more than it was given is given less.
    #[test]
    fn an_encoder_that_overshoots_stays_under_the_target() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.costs = 140;
        let spent: u64 = (0..60).map(|_| u64::from(s.frame(50_000)) * 14 / 600).sum();
        // One frame's worth over: the first, before anything was read.
        assert!(spent <= 3 * 2_500_000 + 125_000, "{spent} in three seconds");
    }

    /// D51 B4g: the time a gate held the frame back is worth nothing, so a
    /// hold buys no larger frame.
    #[test]
    fn a_hold_buys_nothing() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        s.gated = Duration::from_millis(40);
        assert_eq!(s.frame(50_000), 2_000_000);
        assert_eq!(s.frame(50_000), 6_000_000, "the next frame was not held");
    }

    /// A frame fed again has the time since the last encode, not none: its
    /// capture time is the last one's.
    #[test]
    fn a_frame_fed_again_has_its_own_time() {
        let mut s = Session::at(2_500_000, 2_000_000);
        s.frame(50_000);
        assert_eq!(s.again(60_000), 6_000_000);
        assert_eq!(s.again(16_667), 2_000_000);
    }

    /// The jitter of a steady capture does not move the rate.
    #[test]
    fn a_steady_captures_jitter_does_not_move_the_rate() {
        let mut s = Session::at(2_500_000, 2_000_000);
        for us in [48_000, 52_000, 49_500, 50_500, 47_500, 53_000] {
            assert_eq!(s.frame(us), 6_000_000, "{us} µs");
        }
    }

    #[test]
    fn a_frame_is_short_by_its_quantizer_or_by_what_it_took() {
        // A quantizer that text shows, on a frame that cost something.
        assert!(short(4_000, 4_166, Some(200), 64));
        assert!(!short(4_000, 4_166, Some(64), 64), "sharp");
        assert!(
            !short(300, 4_166, Some(200), 64),
            "a still screen, fed again"
        );
        // With no quantizer, a frame that took its share.
        assert!(short(3_200, 4_166, None, 64));
        assert!(!short(3_000, 4_166, None, 64));
    }

    /// The scale is the codec's: 26 of 51 for HEVC and H.264, 64 of 255 for AV1.
    #[test]
    fn a_sharp_quantizer_is_read_on_the_codecs_own_scale() {
        for (name, qp) in [("av1_nvenc", 64), ("hevc_nvenc", 26), ("h264_nvenc", 26)] {
            assert_eq!(sharp_qp(name), qp, "{name}");
        }
    }
}
