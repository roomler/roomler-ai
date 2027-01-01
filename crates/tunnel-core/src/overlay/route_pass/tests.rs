// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
use std::sync::atomic::AtomicU32;
use std::sync::mpsc;

use super::*;
use crate::overlay::said::Lines;

/// `work` in a pass, with what says that its overlay has ended.
pub(crate) fn in_a_pass<R>(work: impl FnOnce(&AtomicBool) -> R) -> R {
    let over = Arc::new(AtomicBool::new(false));
    let pass = Out {
        began: Instant::now(),
        over: over.clone(),
        at: Mutex::default(),
    };
    HERE.sync_scope(Arc::new(pass), || work(&over))
}

/// `work` in a pass whose overlay has ended.
pub(crate) fn in_an_ended_pass<R>(work: impl FnOnce() -> R) -> R {
    in_a_pass(|over| {
        over.store(true, Ordering::Release);
        work()
    })
}

fn one_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The step waits, and a timer of 10 ms goes on: with one thread, and with four. With
/// four it is the thread that took the beat that would have waited for the timer.
#[test]
fn a_step_that_waits_stops_no_timer() {
    for threads in [1, 4] {
        let on = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .unwrap();
        let wakes = Arc::new(AtomicU32::new(0));
        let counts = wakes.clone();
        on.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                counts.fetch_add(1, Ordering::Relaxed);
            }
        });
        let (entered, enters) = mpsc::channel();
        let (go, goes) = mpsc::channel::<()>();
        on.spawn(async move {
            let passes = Passes::with(None, true);
            // As the loop takes its beat: a timer, and then the pass.
            tokio::time::sleep(Duration::from_millis(200)).await;
            passes.begin(false).unwrap().run(async move {
                entered.send(()).unwrap();
                let _ = goes.recv_timeout(Duration::from_secs(20));
            });
            std::future::pending::<()>().await;
        });
        enters.recv_timeout(Duration::from_secs(10)).unwrap();
        let before = wakes.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        let in_it = wakes.load(Ordering::Relaxed) - before;
        go.send(()).unwrap();
        on.shutdown_timeout(Duration::from_secs(5));
        assert!(in_it >= 20, "{threads} threads: {in_it} wakes in a second");
    }
}

#[test]
fn a_pass_begins_behind_what_the_loop_does_in_the_same_go() {
    for holds_its_thread in [true, false] {
        let order = Arc::new(Mutex::new(Vec::new()));
        let theirs = order.clone();
        one_thread().block_on(async {
            let passes = Passes::with(None, holds_its_thread);
            let (done, is_done) = tokio::sync::oneshot::channel();
            passes.begin(false).unwrap().run(async move {
                locked(&theirs).push("the pass");
                done.send(()).unwrap();
            });
            std::thread::sleep(Duration::from_millis(100));
            locked(&order).push("the loop");
            is_done.await.unwrap();
        });
        assert_eq!(*locked(&order), ["the loop", "the pass"]);
    }
}

#[tokio::test]
async fn a_change_that_finds_a_pass_out_is_owed_one_and_a_beat_is_not() {
    let soon = Duration::from_millis(50);
    // (it holds its thread, it was for a change, it is owed)
    for (holds, change, owed) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        let passes = Passes::with(None, holds);
        let turn = passes.begin(false).expect("the first");
        assert!(passes.begin(change).is_none(), "one at a time");
        assert!(tokio::time::timeout(soon, passes.owed()).await.is_err());
        drop(turn);
        let rung = tokio::time::timeout(soon, passes.owed()).await.is_ok();
        assert_eq!(rung, owed, "holds {holds}, for a change {change}");
        assert!(passes.begin(true).is_some(), "the place is free");
        // Owed once.
        assert!(tokio::time::timeout(soon, passes.owed()).await.is_err());
    }
}

#[tokio::test]
async fn an_overlay_whose_first_beat_finds_the_last_ones_pass_is_owed_one() {
    let soon = Duration::from_millis(50);
    for holds_its_thread in [true, false] {
        let on = || Passes::with(Some("roomler-test-3471-owed".into()), holds_its_thread);
        let last = on();
        let turn = last.begin(false).unwrap();
        drop(last);
        let next = on();
        assert!(next.begin(false).is_none(), "one at a time on an adapter");
        drop(turn);
        assert!(tokio::time::timeout(soon, next.owed()).await.is_ok());
        assert!(next.begin(true).is_some());
    }
}

#[tokio::test]
async fn a_pass_that_panics_leaves_its_place() {
    for holds_its_thread in [true, false] {
        let passes = Passes::with(None, holds_its_thread);
        passes.begin(false).unwrap().run(async { panic!("a step") });
        let free = async {
            while passes.begin(false).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let free = tokio::time::timeout(Duration::from_secs(5), free).await;
        assert!(free.is_ok(), "holds its thread: {holds_its_thread}");
    }
}

#[tokio::test]
async fn a_pass_is_mute_from_the_end_of_its_overlay_on() {
    for dropped in [false, true] {
        let passes = Passes::with(None, true);
        let pass = passes.begin(false).unwrap().back.out.clone();
        let asked = || HERE.sync_scope(pass.clone(), || (goes_on("a step"), may_write()));
        assert_eq!(asked(), (true, true));
        // Another one's end is none of its business.
        drop(Passes::with(None, true));
        assert_eq!(asked(), (true, true));
        if dropped {
            drop(passes);
        } else {
            passes.over();
        }
        assert_eq!(asked(), (false, false));
        assert!(goes_on("outside of a pass") && may_write());
    }
}

/// The line names the step and the call it waited in. A second slow pass is not another
/// WARN.
#[test]
fn a_slow_step_is_said_once_with_its_call() {
    const SAYS: &str = "the route guard's pass waited on this step";
    let (lines, _guard) = Lines::start();
    one_thread().block_on(async {
        let passes = Passes::with(None, false);
        for _ in 0..2 {
            passes.begin(false).unwrap().run(async {
                assert!(goes_on("a quick step"));
                asks("QuickCall", || ());
                assert!(goes_on("a slow step"));
                asks("SlowCall", || std::thread::sleep(SLOW));
                asks("QuickCall", || ());
                assert!(goes_on("another quick step"));
            });
            while locked(&passes.slot.state).out.is_some() {
                tokio::task::yield_now().await;
            }
        }
        passes.begin(false).unwrap().run(async {
            assert!(goes_on("a quick step"));
        });
        tokio::task::yield_now().await;
    });
    let said = lines.with(SAYS);
    let levels: Vec<_> = said.iter().map(|s| s.level).collect();
    assert_eq!(levels, [tracing::Level::WARN, tracing::Level::DEBUG]);
    for words in [r#"step="a slow step""#, r#"call="SlowCall""#] {
        assert!(said.iter().all(|s| s.text.contains(words)), "{said:?}");
    }
}

/// At most one pass in ten minutes is told at WARN, and it counts the ones before it.
/// One that is told while it is out is told as it comes back as well.
#[test]
fn slow_passes_are_counted_between_two_that_are_told() {
    let s = Duration::from_secs;
    let start = Instant::now();
    let mut said = Said::default();
    assert_eq!(said.tells(start, s(2), true), Some((0, s(0))));
    assert_eq!(said.tells(start + s(30), s(3), true), None);
    // This one is found out by two beats, and is counted once, as it comes back.
    assert_eq!(said.tells(start + s(60), s(11), false), None);
    assert_eq!(said.tells(start + s(90), s(41), false), None);
    assert_eq!(said.tells(start + s(95), s(46), true), None);
    let next = start + SAID_EVERY;
    assert_eq!(said.tells(next, s(12), false), Some((2, s(46))));
    assert!(said.this_one);
    assert_eq!(said.tells(next + s(5), s(17), true), Some((0, s(0))));
    assert_eq!(said.tells(next + s(30), s(2), true), None);
}
