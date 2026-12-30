// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5485 — what a direct session may make while loss limits what SCTP sends
//! (`webrtc-sctp`'s `limit.rs`): made faster than it leaves, a picture only
//! waits in this process.
//!
//! The limit is a rate; most encoders take one on a ladder's rungs
//! ([`Ladder`]), and some only with a key frame ([`Rungs`]). So the
//! ceiling is a rung that is under the limit, and where a move is a key frame
//! one that has been under it for a while: the limit saws, and each rung it
//! crosses would be one.

use std::time::{Duration, Instant};

use super::aimd::Ladder;

/// How long a higher rung must have been under the limit where a move to it
/// is a key frame.
const RUNG_AFTER: Duration = Duration::from_secs(10);

/// How the session's encoder takes a rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rungs {
    pub ladder: Ladder,
    /// A move is a key frame: it rebuilds the encoder, or resets it.
    pub key_frame: bool,
}

/// The ceiling under the limit.
#[derive(Clone, Copy, Debug, Default)]
pub struct SendLimit {
    rungs: Option<Rungs>,
    /// Bits a second; 0 while nothing is limited.
    ceiling_bps: u32,
    /// Since when a higher rung has been under the limit, and the least that
    /// was in that time.
    higher: Option<(Instant, u32)>,
}

impl SendLimit {
    /// How the encoder takes a rate; `None`: any, at once and for nothing.
    pub fn note_rungs(&mut self, rungs: Option<Rungs>) {
        self.rungs = rungs;
    }

    /// The limit now, bits a second; 0 for none.
    pub fn note(&mut self, limit_bps: u64, now: Instant) {
        let limit = u32::try_from(limit_bps).unwrap_or(u32::MAX);
        let was = self.ceiling_bps;
        let most = super::goodput::under(limit);
        let may = self.rungs.map_or(most, |r| {
            let rungs = r.ladder.rungs().iter().rev();
            rungs.copied().find(|&b| b <= most).unwrap_or(most)
        });
        let costs = self.rungs.is_some_and(|r| r.key_frame);
        if !costs || was == 0 || may <= was {
            self.ceiling_bps = may;
            self.higher = None;
            return;
        }
        let (since, least) = self.higher.map_or((now, may), |(t, b)| (t, b.min(may)));
        self.higher = Some((since, least));
        if now.saturating_duration_since(since) >= RUNG_AFTER {
            self.ceiling_bps = least;
            self.higher = None;
        }
    }

    /// Whether anything is limited.
    pub fn acts(&self) -> bool {
        self.ceiling_bps > 0
    }

    /// A ceiling, or a floor, of `bps` under it.
    pub fn under(&self, bps: u32) -> u32 {
        match self.ceiling_bps {
            0 => bps,
            most => bps.min(most),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(rungs: Option<Rungs>, of: &[(u64, u64)]) -> Vec<u32> {
        let start = Instant::now();
        let mut l = SendLimit::default();
        l.note_rungs(rungs);
        let at = |secs| start + Duration::from_secs(secs);
        of.iter()
            .map(|&(secs, bps)| {
                l.note(bps, at(secs));
                l.under(64_000_000)
            })
            .collect()
    }

    const LADDER: Rungs = Rungs {
        ladder: Ladder::Legacy,
        key_frame: false,
    };
    const KEY_FRAME: Rungs = Rungs {
        key_frame: true,
        ..LADDER
    };

    /// An encoder that takes any rate has 85 % of the limit. On a ladder it has
    /// a rung, which is what it would snap to, and never one over the limit:
    /// 85 % of 2.95 Mbit/s snaps to 3.
    #[test]
    fn the_ceiling_is_a_rung_under_the_limit() {
        let of = [(0, 2_950_000), (1, 0), (2, u64::MAX)];
        assert_eq!(limits(None, &of), [2_507_500, 64_000_000, 64_000_000]);
        assert_eq!(limits(Some(LADDER), &of)[..2], [2_000_000, 64_000_000]);
        assert_eq!(Ladder::Legacy.coarsen(2_507_500), 3_000_000);
        for limit in (90_000..30_000_000).step_by(10_000) {
            let rung = limits(Some(LADDER), &[(0, limit)])[0];
            assert!(u64::from(rung) * 100 <= limit * 85, "{rung} of {limit}");
            let snaps = Ladder::Legacy.coarsen(rung);
            assert!(limit < 120_000 || snaps == rung, "{rung} snaps to {snaps}");
        }
    }

    /// Where a move is a key frame it goes down at once, and up once the higher rung
    /// was under the limit all along for ten seconds, to the least of them. A
    /// limit that saws across a rung costs it one move.
    #[test]
    fn a_move_that_is_a_key_frame_waits_for_a_higher_rung() {
        let saw: Vec<(u64, u64)> = (0..60)
            .map(|s| (s, 2_000_000 + 250_000 * (s % 8)))
            .collect();
        let moves = |r| {
            let mut c = limits(Some(r), &saw);
            c.dedup();
            c
        };
        assert_eq!(moves(KEY_FRAME), [1_500_000]);
        assert!(moves(LADDER).len() > 14, "{:?}", moves(LADDER));

        let up = [
            (0, 2_000_000),
            (1, 5_000_000),
            (10, 7_000_000),
            (11, 9_000_000),
            (12, 9_000_000),
            (22, 9_000_000),
            (23, 1_200_000),
        ];
        let is = [
            1_500_000, 1_500_000, 1_500_000, 3_000_000, 3_000_000, 6_000_000, 1_000_000,
        ];
        assert_eq!(limits(Some(KEY_FRAME), &up), is);
    }
}
