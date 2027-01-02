// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The rules of [`super`] on a clock that the cells move. What a server does with them
//! is in `crates/tests/src/said_in_vain_tests.rs`.

use super::*;
use tokio::time::{advance, pause, timeout};

const SECOND: Duration = Duration::from_secs(1);

/// A connection at `place`, with the default wait.
fn at(place: f64) -> InVain {
    let mut it = InVain::new(16);
    it.place = place;
    it
}

/// In how many seconds from now the connection is due.
async fn due_in(it: &InVain) -> Option<u64> {
    let from = Instant::now();
    let due = timeout(Duration::from_secs(1000), it.due()).await;
    due.ok().map(|()| from.elapsed().as_secs())
}

fn lost(it: &InVain, said: Said) {
    it.handled(Some(said), false, true);
}

fn beat(it: &InVain, away: bool) {
    it.handled(None, true, away);
}

#[tokio::test(start_paused = true)]
async fn a_lost_join_is_due_16_to_36_s_after_the_database_answers() {
    for (place, seconds) in [(0.0, 16), (0.5, 26), (1.0, 36)] {
        let it = at(place);
        lost(&it, Said::Join);
        assert_eq!(due_in(&it).await, None, "the database is still away");
        beat(&it, true);
        assert_eq!(due_in(&it).await, None, "and was away for this beat");
        beat(&it, false);
        assert_eq!(due_in(&it).await, Some(seconds));
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_is_due_where_nothing_was_lost() {
    let it = at(0.0);
    beat(&it, true);
    it.handled(None, false, true);
    beat(&it, false);
    assert_eq!(due_in(&it).await, None);
    let off = InVain::new(0);
    lost(&off, Said::Join);
    beat(&off, false);
    assert_eq!(due_in(&off).await, None, "0 ends none");
}

#[tokio::test(start_paused = true)]
async fn what_most_devices_say_again_by_themselves_has_a_minute_more() {
    let it = at(0.0);
    lost(&it, Said::PublicAddresses);
    lost(&it, Said::Measured);
    beat(&it, false);
    assert_eq!(due_in(&it).await, Some(75));
    lost(&it, Said::Addresses);
    beat(&it, false);
    assert_eq!(due_in(&it).await, Some(16), "a peer is cut off by this one");
}

#[tokio::test(start_paused = true)]
async fn said_again_with_success_nothing_is_due() {
    let it = at(0.0);
    lost(&it, Said::Join);
    lost(&it, Said::Addresses);
    beat(&it, false);
    it.handled(Some(Said::Join), false, false);
    assert_eq!(due_in(&it).await, Some(16), "the addresses are still lost");
    it.handled(Some(Said::Addresses), false, false);
    assert_eq!(due_in(&it).await, None);
    // The answer about one peer is none about the other.
    lost(&it, Said::Relay);
    it.handled(Some(Said::Relay), false, false);
    beat(&it, false);
    assert_eq!(due_in(&it).await, Some(16));
}

#[tokio::test(start_paused = true)]
async fn a_database_that_goes_away_again_starts_the_wait_anew() {
    let it = at(0.0);
    lost(&it, Said::Join);
    for _ in 0..20 {
        beat(&it, false);
        advance(10 * SECOND).await;
        beat(&it, true);
        assert_eq!(due_in(&it).await, None);
    }
    beat(&it, false);
    assert_eq!(due_in(&it).await, Some(16));
}

#[tokio::test(start_paused = true)]
async fn the_wait_is_heard_by_whoever_waits_already() {
    let it = at(0.0);
    lost(&it, Said::Join);
    let from = Instant::now();
    tokio::join!(it.due(), async {
        tokio::time::sleep(5 * SECOND).await;
        beat(&it, false);
        it.not_for(30 * SECOND);
    });
    assert_eq!(from.elapsed().as_secs(), 35);
}

#[tokio::test(start_paused = true)]
async fn a_lost_join_goes_before_a_tunnel_that_has_had_its_five_minutes() {
    for (said, goes) in [
        (Said::Join, true),
        (Said::Hello, true),
        (Said::Addresses, false),
        (Said::Relay, false),
    ] {
        let it = at(0.0);
        lost(&it, said);
        advance(600 * SECOND).await;
        assert!(!it.goes_before_a_tunnel(), "the database is still away");
        beat(&it, false);
        it.due().await;
        // Looked at again and again, which does not count anew.
        for _ in 0..59 {
            it.not_for(LOOK_AGAIN);
            it.due().await;
            assert!(!it.goes_before_a_tunnel(), "{said:?}");
        }
        it.not_for(LOOK_AGAIN);
        it.due().await;
        assert_eq!(it.goes_before_a_tunnel(), goes, "{said:?}");
    }
}

#[tokio::test]
async fn a_device_is_left_alone_longer_each_time_and_others_are_not() {
    pause();
    let (ends, agent) = (Ends::default(), ObjectId::new());
    for minutes in [5, 10, 20, 40, 60, 60] {
        assert_eq!(ends.may(agent), Ok(()));
        let alone = minutes * 60 * SECOND;
        assert_eq!(ends.may(agent), Err(alone));
        assert_eq!(ends.may(ObjectId::new()), Ok(()), "another device");
        advance(alone - SECOND).await;
        assert_eq!(ends.may(agent), Err(SECOND));
        advance(SECOND).await;
    }
    advance(FORGOTTEN).await;
    assert_eq!(ends.may(agent), Ok(()));
    assert_eq!(ends.may(agent), Err(LEFT_ALONE[0]), "a first one again");
    assert_eq!(ends.0.lock().unwrap().len(), 1, "the others are forgotten");
}

#[tokio::test(start_paused = true)]
async fn the_ends_that_are_remembered_are_bounded() {
    let ends = Ends::default();
    for _ in 0..REMEMBERED {
        // Not through `may`, which looks at each of them.
        let mut map = ends.0.lock().unwrap();
        map.insert(ObjectId::new(), (Instant::now(), 1));
    }
    assert_eq!(ends.may(ObjectId::new()), Err(LEFT_ALONE[0]));
    advance(FORGOTTEN).await;
    assert_eq!(ends.may(ObjectId::new()), Ok(()));
}

#[test]
fn the_log_names_what_was_lost() {
    let it = at(0.0);
    lost(&it, Said::Ticket);
    lost(&it, Said::Join);
    lost(&it, Said::Join);
    assert_eq!(format!("{:?}", it.lost()), "[Ticket, Join]");
}
