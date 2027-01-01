// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The four answers to a weak direct path in one session: lost packets
//! repaired by time (#5424), the rate that follows the loss (#5485), no settle
//! key frame where the path does not carry one (#5465), and a frame's share of
//! the target (#5484). Each has its own cells; these are for what they do to
//! each other. With all four on, and with each one sent back alone, the others
//! do what they do in their own cells.
//!
//! The person is at the light desk of `limited.rs`, letters and a scroll now
//! and then, and the pump makes its calls in the order of [`settled`]'s.
//!
//! What it does not prove: the encoder is a number of bytes, so what its
//! share makes of a picture is not in here (`frame_share_cells.rs`).

use super::*;
use crate::encode::charge::{Gate, GateClock};
use crate::encode::frame_share::{Ask, FrameShare, Manner};
use crate::encode::rate_profile::SettleKeyframeGate;
use crate::media_paths::{Entries, parse, resolve};
use crate::media_settle::SettleWatch;

/// An encoder opened at 60 frames a second, and the settle key frame it makes.
const FPS: u32 = 60;
const KEY_FRAME: usize = 600_000;

/// Which of the four a session runs, each read where the daemon reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Runs {
    recovery: bool,
    pace: bool,
    settle: bool,
    share: bool,
}

impl Runs {
    /// The session of a device whose `rc_media_legacy` is `legacy`.
    fn with(legacy: Option<&str>) -> Self {
        let paths = resolve(&parse(legacy), &Entries::default());
        let policy = crate::rc_transport::Policy::default().for_paths(&paths);
        let sampler = DeliverySampler::new(true).on_paths(&paths);
        let mut sampler = sampler.sharing(&paths);
        Self {
            recovery: policy.sctp_recovery,
            pace: policy.sctp_pace,
            settle: sampler.settle.is_some(),
            share: sampler.share(FPS).is_some(),
        }
    }
}

/// What the four did in one run.
#[derive(Debug, Default)]
struct Did {
    /// The share of the packets that was lost, and the 1 s timer's expiries.
    lost: f64,
    t3: u64,
    /// Settle key frames that went after the opening one, and that did not.
    went: u32,
    withheld: u32,
    /// The bytes of the scrolls' pictures, and what the encoder's own share
    /// would have made of them.
    scrolls: usize,
    own: usize,
    /// The letters that waited over 500 ms for the picture that shows them.
    late: usize,
    letters: usize,
    /// The share of the pump's passes with the limit by loss on.
    limited: f64,
}

async fn at_work(way: &Way, seed: u64, secs: u64, runs: Runs) -> Did {
    let ticks = desk(Screen::Light, seed, secs);
    let path = way.path(seed, &Arc::default());
    let came = Arc::new(StdMutex::new(vec![None; ticks.len()]));
    let (agent, viewer) =
        associate(path.agent, path.viewer, Arc::clone(&came), runs.recovery).await;
    if runs.pace {
        agent.limit_by_loss().await;
    }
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
    let mut settles = SettleKeyframeGate::new(10, Duration::from_secs(5));
    let (mut share, mut held) = (FrameShare::default(), GateClock::default());
    let mut takes = SendLimit::default();
    let start = link_now();
    let mut did = Did::default();
    let mut owed = 0_usize;
    for (k, &(at, new)) in ticks.iter().enumerate() {
        tokio::time::sleep_until(tokio::time::Instant::from_std(start + at)).await;
        let now = link_now();
        let limit = crate::media_delivery::limit_by_loss(&gauges, false);
        did.limited += f64::from(u8::from(limit > 0)) / ticks.len() as f64;
        takes.note(limit, now);
        watch.pass(now, || Some(clock.clone()), || Some(gauges.clone()));
        owed = owed.max(new.len);
        if tx.capacity() == 0 {
            held.skipped(now);
            continue;
        }
        held.passed(now);
        let mut key = k == 0;
        if new.len > 0 {
            settles.note_real_frame();
        } else if settles.should_fire_on_settle(now).is_some() {
            if runs.settle && watch.withholds(now) {
                did.withheld += 1;
            } else {
                did.went += 1;
                key = true;
            }
        }
        let target = takes.under(8_000_000);
        let ask = Ask {
            pts: i64::try_from(at.as_micros()).unwrap(),
            now,
            gate: Gate {
                gated: held.take(),
                interval: Duration::from_secs(1) / FPS,
            },
            interval: Duration::from_secs(1) / FPS,
            target_bps: target,
            maxrate_bps: target,
            key,
            changed: Some(300),
            manner: Manner::of("av1_nvenc"),
        };
        let own = (target / FPS / 8) as usize;
        let most = if runs.share {
            (share.give(ask).bps / FPS / 8) as usize
        } else {
            own
        };
        let len = if key {
            KEY_FRAME
        } else {
            owed.min(most).max(200)
        };
        if tx.try_send((k, len)).is_ok() {
            share.spent(len, owed > len);
            if new.scroll && !key {
                did.scrolls += len;
                did.own += owed.min(own).max(200);
            }
            owed = 0;
            watch.handed(now, len as u64, true);
            if key {
                watch.key();
            }
        }
    }
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(20), sender).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    did.t3 = gauges.peek().t3_expiries;
    let _ = agent.close().await;
    let _ = viewer.close().await;
    let flown = (path.sent)();
    let data = || flown.iter().filter(|p| !p.data.is_empty());
    did.lost = data().filter(|p| p.lost).count() as f64 / data().count() as f64;
    let came = came.lock().unwrap();
    let mut shows: Option<Instant> = None;
    for (k, &(at, new)) in ticks.iter().enumerate().rev() {
        shows = came[k].map_or(shows, |at| Some(shows.map_or(at, |s| s.min(at))));
        let waited = shows.map(|t| t.saturating_duration_since(start + at));
        did.letters += usize::from(new.letter);
        did.late += usize::from(new.letter && waited.is_some_and(|w| w > ms(500)));
    }
    did
}

/// All four are on by default, and each goes back alone by its own name. Only
/// the rate that follows the loss stands on another: it goes with the repair.
#[test]
fn each_of_the_four_goes_back_alone() {
    let all = Runs::with(None);
    let on = Runs {
        recovery: true,
        pace: true,
        settle: true,
        share: true,
    };
    assert_eq!(all, on);
    let without = |name| Runs::with(Some(name));
    assert_eq!(
        without("sctp_recovery"),
        Runs {
            recovery: false,
            pace: false,
            ..on
        }
    );
    assert_eq!(without("sctp_pace"), Runs { pace: false, ..on });
    assert_eq!(
        without("settle_fit"),
        Runs {
            settle: false,
            ..on
        }
    );
    assert_eq!(without("frame_share"), Runs { share: false, ..on });
}

/// On a path that drops what is over 2.5 Mbit/s, two minutes. What each is held
/// to where it runs is its own cells' word, and where it does not the same
/// number says that it was needed.
#[tokio::test(start_paused = true)]
async fn each_of_the_four_does_its_own_beside_the_others() {
    for legacy in [
        None,
        Some("sctp_recovery"),
        Some("sctp_pace"),
        Some("settle_fit"),
        Some("frame_share"),
    ] {
        let runs = Runs::with(legacy);
        let did = at_work(&Way::limited(LIMIT), 1, 120, runs).await;
        let name = format!("without {legacy:?}: {did:?}");
        println!("{name}");
        // #5424: no loss waits for the timer.
        assert_eq!(did.t3 == 0, runs.recovery, "{name}");
        // #5485: under a twentieth is lost, and with the repair alone a tenth.
        if runs.pace {
            assert!(did.lost < 0.05, "{name}");
        } else if runs.recovery {
            assert!(did.lost > 0.1, "{name}");
        }
        // #5465: a key frame is withheld, and all but a few are. With the
        // limit's rate to go by, none goes.
        assert_eq!(did.withheld > did.went, runs.settle, "{name}");
        assert_eq!(did.went == 0, runs.settle && runs.pace, "{name}");
        // #5484: a scroll gets more than the encoder's own share, under the
        // limit twice as much, and without it exactly that.
        let more = did.scrolls as f64 / did.own as f64;
        if runs.share {
            assert!(more > if runs.pace { 2.0 } else { 1.2 }, "{more}, {name}");
        } else {
            assert_eq!(did.scrolls, did.own, "{name}");
        }
        // And what they are for: a letter in fifty waits over 500 ms at most,
        // and without the repair, the pace or the rule over one in ten.
        let weak = !(runs.recovery && runs.pace && runs.settle);
        let late = did.late as f64 / did.letters as f64;
        assert!(
            if weak { late > 0.1 } else { late < 0.02 },
            "{late}, {name}"
        );
    }
}

/// What the limit and the settle rule do together that neither does alone, on
/// a path that loses by itself and has no limit, in the weather #5424 captured.
/// The limit climbs while more is asked of it, and on a light screen the settle
/// key frame is what asks. Without it the limit stays on, so a scroll is given
/// about half the bytes, and a letter waits less often than without either.
/// It is a price and not a goal: a change that moves it moves this cell.
#[tokio::test(start_paused = true)]
async fn what_the_four_cost_where_the_path_itself_loses() {
    let way = open(Some(Weather::CLUSTERED));
    let mut sums = Vec::new();
    for legacy in [None, Some("sctp_pace"), Some("settle_fit")] {
        let (mut scrolls, mut late, mut limited) = (0, 0, 0.0);
        for seed in 1..=3 {
            let did = at_work(&way, seed, 240, Runs::with(legacy)).await;
            scrolls += did.scrolls;
            late += did.late;
            limited += did.limited / 3.0;
        }
        println!("without {legacy:?}: {scrolls} B, {late} late, limited {limited:.2}");
        sums.push((scrolls as f64, late, limited));
    }
    let (all, no_pace, no_settle) = (sums[0], sums[1], sums[2]);
    let given = all.0 / no_pace.0;
    assert!((0.25..0.75).contains(&given), "{given} of a scroll's bytes");
    assert!(
        all.2 > 0.5 && all.2 > 1.5 * no_settle.2,
        "the limit stays on"
    );
    assert!(all.1 < no_pace.1 && all.1 * 2 < no_settle.1, "late letters");
}
