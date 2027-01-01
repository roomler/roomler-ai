// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3618: the server holds the pair on `/derp`, and says so again about 30 ms after a start.
//! The end that starts is on its floor by then, and an echo can wait there.

use super::*;
use roomler_ai_remote_control::signaling::RelayStrategyWire;

impl End {
    /// The runtime's arm for the server's push.
    async fn is_pinned(&mut self) {
        let link = self
            .rt
            .pin_to_derp(
                &mut self.wg,
                &mut self.by_node,
                &self.tun,
                self.relay.as_mut().unwrap(),
                &self.peers,
                self.nid,
                LIMIT,
                None,
            )
            .await;
        let link = link.expect("a /derp link");
        self.rt
            .install_ready(
                &mut self.wg,
                &mut self.by_node,
                &self.tun,
                link,
                &mut self.bq,
            )
            .await;
    }
}

/// The push finds the floor with the echo of a moment ago on it, and a link goes in that is
/// one on `/derp` too. The echo waits for that one, and it is asked there as on the floor:
/// at once, and again where `/derp` was not up yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_a_moment_after_the_start_costs_no_echo() {
    let _env = direct::MBB_ENV.lock().await;
    let rows = [(0, false), (1, false), (0, true), (1, true)];
    all_at_once(rows.map(|(up, late)| move || the_echo_outlives_the_pin(up, late))).await;
}

async fn the_echo_outlives_the_pin(up: usize, late: bool) {
    let what = format!("{up} restarts, /derp is up late: {late}");
    let mut t = Two::on_turn_with_a_probe(1 - up).await;
    if late {
        derp_comes_later(&t, up);
    }
    let e = &mut t.ends[up];
    e.peers.get_mut(&e.nid).unwrap().relay_strategy = Some(RelayStrategyWire::Derp);
    e.restarts(false).await;
    let r = e.relay.as_ref().unwrap();
    assert!(!r.is_tracking(&e.nid), "it has what the server wants");
    e.says(b"echo").await;
    e.is_pinned().await;
    let took = t.is_answered(up, None, &what).await;
    println!("{what}, pinned: {took:?}");
    assert!(took < SOON, "{what}: {took:?}");
}

/// A relay of another kind is given up for the pin at once, whatever comes of the pin: the
/// server has called it broken.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_ends_a_turn_link_with_or_without_a_link_for_it() {
    let _env = direct::MBB_ENV.lock().await;
    for derp in [true, false] {
        let mut t = Two::on_turn_with_a_probe(1).await;
        let e = &mut t.ends[0];
        if !derp {
            e.mux.mark_down();
        }
        let link =
            e.rt.pin_to_derp(
                &mut e.wg,
                &mut e.by_node,
                &e.tun,
                e.relay.as_mut().unwrap(),
                &e.peers,
                e.nid,
                LIMIT,
                None,
            )
            .await;
        assert_eq!(link.is_some(), derp);
        assert_eq!(e.on(), derp.then_some(RelayKind::Turn), "until it goes in");
        assert_eq!(e.wg.peer_handshake_done(&e.pk).is_some(), derp);
    }
}
