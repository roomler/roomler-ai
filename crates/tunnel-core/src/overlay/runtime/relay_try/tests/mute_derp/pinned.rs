// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5321: the server holds the pair on `/derp`, and nobody answers there.

use roomler_ai_remote_control::signaling::RelayStrategyWire;

use super::*;

/// The length of the server's pin.
const HALF_HOUR: Duration = Duration::from_secs(1_800);

impl End {
    fn relay(&mut self) -> &mut RelayCoordinator {
        self.relay.as_mut().unwrap()
    }

    /// What the loop does with the server's pin.
    async fn pin(&mut self, ttl: Duration) {
        let r = self.relay.as_mut().unwrap();
        if r.ends_nothing(&self.nid, ttl) {
            return;
        }
        let (probes, bq) = (&mut self.probes, &mut self.bq);
        self.rt
            .end_try_for_pin(&self.nid, &mut self.wg, &mut self.by_node, r, probes, bq)
            .await;
        let link = self
            .rt
            .pin_to_derp(
                &mut self.wg,
                &mut self.by_node,
                &self.tun,
                r,
                &self.peers,
                self.nid,
                ttl,
                None,
            )
            .await;
        if let Some(link) = link {
            self.rt
                .install_ready(&mut self.wg, &mut self.by_node, &self.tun, link, bq)
                .await;
        }
    }

    /// A delta brings the server's verdict on the pair.
    async fn hears_the_verdict(&mut self, verdict: RelayStrategyWire) {
        self.peers.get_mut(&self.nid).unwrap().relay_strategy = Some(verdict);
        self.walk(None).await;
    }

    fn has_the_pin(&mut self) -> bool {
        let nid = self.nid;
        self.relay().forced_derp_active(&nid)
    }

    /// Its relay requests since the last look. Does each say that the peer does not answer
    /// over `/derp`?
    fn asks(&mut self) -> Vec<bool> {
        std::iter::from_fn(|| self.to_server.try_recv().ok())
            .filter_map(|m| match m {
                ClientMsg::OverlayRelayRequest {
                    derp_unanswered, ..
                } => Some(derp_unanswered),
                _ => None,
            })
            .collect()
    }
}

impl Two {
    /// The pair is held on `/derp` by a server that takes the word. An end that is not
    /// `new` is on the release before this one: it leaves a silent `/derp` where no pin holds
    /// it there, and does not know the word.
    async fn held(&mut self, new: [bool; 2]) {
        for (e, new) in self.ends.iter_mut().zip(new) {
            e.leaves(true);
            e.relay().set_takes_unanswered(new);
            e.hears_the_verdict(RelayStrategyWire::Derp).await;
            e.pin(HALF_HOUR).await;
            e.asks();
            assert!(e.has_the_pin() && e.on() == DERP);
        }
    }

    /// What the server makes of the requests. On the word it ends the pin: both ends hear the
    /// verdict that the pair has without it, and then the one that did not say it is told.
    /// What each end had asked.
    async fn server(&mut self, anchor: usize) -> [Vec<bool>; 2] {
        let asked = [self.ends[0].asks(), self.ends[1].asks()];
        for (says, asks) in asked.iter().enumerate() {
            if !asks.contains(&true) {
                continue;
            }
            for (i, e) in self.ends.iter_mut().enumerate() {
                let verdict = if i == anchor {
                    RelayStrategyWire::SingleRelayAnchor
                } else {
                    RelayStrategyWire::SingleRelayDialer
                };
                e.hears_the_verdict(verdict).await;
            }
            self.ends[1 - says].pin(Duration::ZERO).await;
        }
        asked
    }

    /// `/derp` worked for the pinned pair and stops, or takes nothing from the start.
    async fn held_and_silent(worked: bool, anchor: usize, new: [bool; 2]) -> Self {
        let mut t = if worked {
            Self::on_derp([true; 2]).await.with_a_dialler(anchor)
        } else {
            Self::made([true; 2], true).await.with_a_dialler(anchor)
        };
        t.held(new).await;
        if worked {
            t.until("/derp carries under the pin", Self::hears).await;
            t.cut.iter().for_each(|c| c.store(true, Relaxed));
        }
        t.talk(5).await;
        for e in &mut t.ends {
            e.health().await;
            e.age(14);
            e.tick().await;
            assert_eq!(e.asks(), [false; 0], "/derp has its 15 s");
            // One that worked is given up first.
            e.age(if worked { 77 } else { 1 });
            e.tick().await;
            assert_eq!(e.on(), DERP);
        }
        t
    }
}

/// The four rows of the issue, for a pair that the server holds on `/derp`. Both ends say
/// that nobody answers, the server ends the pin, and the pair goes over to the relay as one
/// without a pin does. That was so once the pin had ended, half an hour later, or when the
/// end without `/derp` noticed it.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_pair_without_derp_goes_over_to_the_relay() {
    let rows = [(true, 0), (true, 1), (false, 0), (false, 1)];
    all_at_once(rows.map(|(worked, anchor)| move || the_pin_ends(worked, anchor))).await;
}

async fn the_pin_ends(worked: bool, anchor: usize) {
    let row = format!("worked {worked}, anchor {anchor}");
    let mut t = Two::held_and_silent(worked, anchor, [true; 2]).await;
    assert!(!t.ends.iter_mut().any(End::has_the_pin), "{row}: given up");
    let asked = t.server(anchor).await;
    assert_eq!(asked, [[true]; 2], "{row}: each says it once");
    let (a, d) = t.parts(anchor);
    a.is_ready(Some(true)).await;
    let r = a.leg.local_addr().unwrap();
    d.hears_of(&[r]);
    d.tick().await;
    assert_eq!(d.on(), DERP, "{row}: it is asked first");
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
    for e in &mut t.ends {
        e.tick().await;
        assert!(e.asks().is_empty() && e.links() == 1, "{row}: once");
    }
}

/// One end's word is enough. The other one is on a release before this: it says nothing, and
/// does with the end of the pin what it did with that before.
#[tokio::test(flavor = "multi_thread")]
async fn the_word_of_one_end_is_enough() {
    let rows = [(true, 0), (true, 1), (false, 0), (false, 1)];
    all_at_once(rows.map(|(worked, says)| move || one_end_says_it(worked, says))).await;
}

async fn one_end_says_it(worked: bool, says: usize) {
    let row = format!("worked {worked}, end {says} says it");
    let new = [says == 0, says == 1];
    let mut t = Two::held_and_silent(worked, 0, new).await;
    assert_eq!(
        [t.ends[0].has_the_pin(), t.ends[1].has_the_pin()],
        [!new[0], !new[1]]
    );
    let asked = t.server(0).await;
    assert_eq!(asked[says], [true], "{row}");
    assert!(asked[1 - says].is_empty(), "{row}");
    assert!(!t.ends.iter_mut().any(End::has_the_pin), "{row}: ended");
    let (a, d) = t.parts(0);
    a.is_ready(Some(true)).await;
    let r = a.leg.local_addr().unwrap();
    d.hears_of(&[r]);
    for e in &mut t.ends {
        e.walk(None).await;
        e.tick().await;
    }
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
}

/// Only one end has noticed, and the other one hears from the server that the pin is over. It
/// does not wait until it sees for itself that nobody answers: it dials at its next look. An
/// anchor asks for its relay, and that request says why too.
#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_is_told_does_not_wait_itself() {
    all_at_once([0, 1].map(|says| move || one_end_tells_the_other(says))).await;
}

async fn one_end_tells_the_other(says: usize) {
    let mut t = Two::made([true; 2], true).await.with_a_dialler(0);
    t.held([true; 2]).await;
    t.talk(5).await;
    let e = &mut t.ends[says];
    e.health().await;
    e.age(15);
    e.tick().await;
    assert!(!e.has_the_pin(), "end {says} says it");
    assert!(t.ends[1 - says].has_the_pin());
    let asked = t.server(0).await;
    assert_eq!(asked[says], [true], "end {says}");
    assert!(asked[1 - says].is_empty(), "end {says}");
    let then: &[bool] = if says == 0 { &[] } else { &[true] };
    assert_eq!(t.ends[0].asks(), then, "end {says}: the anchor, when told");
    let (a, d) = t.parts(0);
    a.is_ready(Some(true)).await;
    let r = a.leg.local_addr().unwrap();
    d.hears_of(&[r]);
    d.walk(None).await;
    d.tick().await;
    assert_eq!(d.links(), 1, "end {says}: it dials at once");
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
}

/// That news can be out of date: an end that was away hears of the end of its pin at its next
/// join, and by then `/derp` may carry again. It asks for no more than an end on the release
/// before this one does. An anchor asks for its relay either way, and now the request says the
/// word: that is one of the eight that the server takes. The peer answers over `/derp`, and the
/// news is forgotten: the pair stays there, on one link, and no second request follows.
#[tokio::test(flavor = "multi_thread")]
async fn an_end_of_a_pin_that_is_out_of_date_costs_one_word() {
    let rows = [(0, false), (0, true), (1, false), (1, true)];
    all_at_once(rows.map(|(told, new)| move || told_while_derp_carries(told, new))).await;
}

async fn told_while_derp_carries(told: usize, new: bool) {
    let row = format!("end {told}, new {new}");
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(0);
    t.held([new; 2]).await;
    t.until("/derp carries under the pin", Two::hears).await;
    let verdict = match told {
        0 => RelayStrategyWire::SingleRelayAnchor,
        _ => RelayStrategyWire::SingleRelayDialer,
    };
    t.ends[told].hears_the_verdict(verdict).await;
    t.ends[told].pin(Duration::ZERO).await;
    t.ends[told].walk(None).await;
    let asked: &[bool] = if told == 0 { &[new] } else { &[] };
    assert_eq!(t.ends[told].asks(), asked, "{row}");

    t.until("/derp carries on", Two::hears).await;
    t.ends[told].tick().await;
    let nid = t.ends[told].nid;
    assert!(!t.ends[told].relay().is_derp_mute(&nid), "{row}: forgotten");
    for _ in 0..6 {
        t.talk_without_a_gap(5).await;
        let e = &mut t.ends[told];
        e.age(20);
        let since = e.since();
        e.tick().await;
        e.walk(None).await;
        assert_eq!((e.on(), e.since(), e.links()), (DERP, since, 0), "{row}");
        assert_eq!(e.asks(), [false; 0], "{row}: no second request");
    }
}

/// A pair whose `/derp` carries keeps its pin and its link, and its server hears nothing. With
/// `ROOMLERD_OVERLAY_DERP_MUTE_RELAY=0` so does one whose `/derp` is silent, as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_stays_where_derp_carries_and_with_the_switch_off() {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(0);
    t.held([true; 2]).await;
    t.until("/derp carries under the pin", Two::hears).await;
    for _ in 0..6 {
        t.talk_without_a_gap(5).await;
        for e in &mut t.ends {
            e.age(20);
            let since = e.since();
            e.tick().await;
            assert_eq!((e.since(), e.asks()), (since, vec![]), "the same link");
            assert!(e.has_the_pin());
        }
    }
    for e in &mut t.ends {
        e.leaves(false);
    }
    t.cut.iter().for_each(|c| c.store(true, Relaxed));
    t.talk(5).await;
    for _ in 0..3 {
        for e in &mut t.ends {
            e.age(91);
            e.tick().await;
            e.walk(None).await;
            assert_eq!((e.on(), e.asks()), (DERP, vec![]));
            assert!(e.has_the_pin());
        }
    }
}
