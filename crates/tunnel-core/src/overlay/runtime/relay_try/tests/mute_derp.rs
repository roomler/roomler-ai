// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5321: `/derp` reaches one end of the pair and not the other, and a relay would carry
//! it. One end owns the relay address (the anchor), the other one dials it.

use super::*;

mod pinned;

const TURN: Option<RelayKind> = Some(RelayKind::Turn);
const DERP: Option<RelayKind> = Some(RelayKind::Derp);

impl End {
    /// The 5 s tick.
    async fn tick(&mut self) {
        self.health().await;
        self.sweep_probes(SweepCause::Tick).await;
        self.look().await;
    }

    /// Its link was made, and brought its last packet, that much earlier.
    fn age(&mut self, secs: u64) {
        let e = self.by_node.get_mut(&self.nid).unwrap();
        e.since -= Duration::from_secs(secs);
        e.last_rx_at -= Duration::from_secs(secs);
    }

    /// The netmap brings the peer's relay addresses.
    fn hears_of(&mut self, at: &[SocketAddr]) {
        let np = self.peers.get_mut(&self.nid).unwrap();
        np.endpoints = at.iter().map(|a| a.to_string()).collect();
    }

    /// How many relay links it made.
    fn links(&self) -> u64 {
        self.bq.epoch
    }

    fn leaves(&mut self, on: bool) {
        self.relay.as_mut().unwrap().leaves_mute_derp = on;
    }
}

impl Two {
    /// The pair has a single relay for its better tier, and `anchor` owns the address: UDP
    /// is closed to it.
    fn with_a_dialler(mut self, anchor: usize) -> Self {
        let at = [0, 1].map(|i| self.ends[i].leg.local_addr().unwrap().to_string());
        for (i, e) in self.ends.iter_mut().enumerate() {
            let np = e.peers.get_mut(&e.nid).unwrap();
            np.supports_relay_single = true;
            np.endpoints.clear();
            np.srflx_endpoints.clear();
            if i == anchor {
                np.srflx_endpoints.push(at[1 - i].clone());
            }
            let r = e.relay.as_mut().unwrap();
            r.set_udp_relay_ok(i != anchor);
            let leg: Arc<dyn RelayConn> = e.leg.clone();
            r.dials_from = Some(leg);
        }
        self
    }

    /// The anchor, and the end that dials.
    fn parts(&mut self, anchor: usize) -> (&mut End, &mut End) {
        let [a, b] = &mut self.ends;
        if anchor == 0 { (a, b) } else { (b, a) }
    }

    /// `/derp` takes nothing any more, and each end gives the link up that it has there.
    async fn derp_stops(&mut self) {
        self.cut.iter().for_each(|c| c.store(true, Relaxed));
        self.talk(5).await;
        for e in &mut self.ends {
            e.health().await;
            e.said();
            e.age(91);
            e.tick().await;
            assert_eq!(e.on(), DERP, "it is on its next /derp link");
        }
    }
}

/// The four rows of the issue: `/derp` worked and stopped, or never came up, and the one end
/// or the other dials. The anchor has an address, the other end knows it, and the pair has a
/// carrier.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_without_derp_goes_over_to_the_relay_it_has() {
    let rows = [(true, 0), (true, 1), (false, 0), (false, 1)];
    all_at_once(rows.map(|(worked, anchor)| move || it_goes_over(worked, anchor))).await;
}

async fn it_goes_over(worked: bool, anchor: usize) {
    let t = if worked {
        Two::on_derp([true; 2]).await
    } else {
        Two::made([true; 2], true).await
    };
    let mut t = t.with_a_dialler(anchor);
    t.derp_stops().await;
    let (a, d) = t.parts(anchor);
    assert_eq!((a.said().0, d.said().0), (1, 0), "the anchor asks");
    d.tick().await;
    assert_eq!(d.links(), 0, "there is no address yet");
    a.is_ready(Some(true)).await;
    let r = a.leg.local_addr().unwrap();
    d.hears_of(&[r]);
    d.tick().await;
    assert_eq!(
        d.on(),
        DERP,
        "worked {worked}, anchor {anchor}: it is asked first"
    );
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
    let (a, d) = t.parts(anchor);
    assert_eq!((a.said().0, d.said()), (0, (0, 0)), "nothing more is asked");
    assert_eq!((a.links(), d.links()), (1, 1));
    assert_eq!(d.was_on, [DERP, TURN]);
}

/// A first `/derp` link has 15 s for its answer, as long as a relay link waits beside it.
/// Then the address is dialled. Not for a pair that the server holds on `/derp`, and not for
/// a peer that the server calls gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_derp_link_has_its_time_before_the_address_is_dialled() {
    let mut t = Two::made([true; 2], true).await.with_a_dialler(0);
    let r = t.ends[0].leg.local_addr().unwrap();
    let d = &mut t.ends[1];
    d.hears_of(&[r]);
    d.age(9);
    d.tick().await;
    assert_eq!(d.links(), 0, "it has its time");
    d.age(6);

    d.peers.get_mut(&d.nid).unwrap().reachable = false;
    d.sweep_probes(SweepCause::Tick).await;
    assert_eq!(d.links(), 0, "a peer that is gone is not dialled");
    d.peers.get_mut(&d.nid).unwrap().reachable = true;

    let pin = Duration::from_millis(400);
    let _ = d.relay.as_mut().unwrap().force_derp(d.nid, pin, None);
    d.tick().await;
    assert_eq!(d.links(), 0, "nor one of a pair that is pinned to /derp");
    tokio::time::sleep(pin).await;
    d.tick().await;
    assert_eq!((d.links(), d.on()), (1, DERP), "it is dialled beside /derp");
    for _ in 0..3 {
        d.tick().await;
    }
    assert_eq!(d.links(), 1, "once");
    assert_eq!(d.said().0, 1, "the first walk's request is the only one");
}

/// Nobody has answered over `/derp` yet, and a relay link is ready, at the pair's birth or
/// after `/derp` had its 15 s. It takes the place on an answer only.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_nobody_met_does_not_take_the_place() {
    let rows = [
        (Some(true), 0),
        (None, 0),
        (Some(true), MUTE_RELAY_AFTER.as_secs()),
        (None, MUTE_RELAY_AFTER.as_secs()),
    ];
    all_at_once(rows.map(|(quic, late)| move || nobody_met_it_yet(quic, late))).await;
}

async fn nobody_met_it_yet(quic: Option<bool>, late: u64) {
    let mut t = Two::made([true; 2], true).await;
    let e = &mut t.ends[0];
    e.rt.relay_try.derp_mute = Duration::from_millis(100);
    e.age(late);
    e.is_ready(quic).await;
    t.talk(30).await;
    let e = &t.ends[0];
    assert_eq!((&e.was_on[..], e.links()), (&[DERP][..], 1), "{quic:?}");
    assert!(e.bq.in_flight.contains_key(&e.nid), "it is still tried");
    t.ends[1].is_ready(quic.map(|_| false)).await;
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
}

/// A start: the server's first word makes the end that dials in the end the owner of the
/// address, and it has one a moment later. Then the roles are the other way round. It does not
/// wait on its own address, where nobody dials it, and dials the other one's when that is out.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_with_the_roles_the_other_way_round() {
    let mut t = Two::made([true; 2], true).await;
    let d = &mut t.ends[1];
    d.rt.relay_try.derp_mute = Duration::from_millis(100);
    d.is_ready(Some(true)).await;
    let mut t = t.with_a_dialler(0);
    let own: Arc<dyn RelayConn> = leg().await;
    t.ends[1].relay.as_mut().unwrap().dials_from = Some(own);
    t.talk(30).await;
    let [a, d] = &mut t.ends;
    assert_eq!(d.on(), DERP, "nobody met it");
    d.tick().await;
    assert_eq!(d.links(), 1, "there is no address to dial yet");
    a.is_ready(Some(true)).await;
    d.hears_of(&[a.leg.local_addr().unwrap()]);
    d.tick().await;
    assert_eq!(d.links(), 2, "it dials, in the place of its own address");
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
    for e in &t.ends {
        assert_eq!(e.was_on, [DERP, TURN]);
    }
}

/// The relay is stopped too. Neither end leaves its `/derp` link, however many of them die:
/// the same address is not dialled each time, and from the third death on a relay is asked for
/// after a wait. `/derp` comes back, and the pair is there with the next handshake.
#[tokio::test(flavor = "multi_thread")]
async fn where_the_relay_is_stopped_too_the_pair_stays_on_derp() {
    all_at_once([0, 1].map(|anchor| move || both_are_stopped(anchor))).await;
}

async fn both_are_stopped(anchor: usize) {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(anchor);
    for e in &mut t.ends {
        e.leg.lose.store(u8::MAX, Relaxed);
        e.rt.relay_try.window = SHORT;
        e.rt.relay_try.derp_mute = Duration::from_millis(100);
    }
    t.derp_stops().await;
    let mut asked = 0;
    for _ in 0..8 {
        let (a, d) = t.parts(anchor);
        let requests = a.said().0;
        asked += requests;
        if requests > 0 {
            a.is_ready(Some(true)).await;
        }
        let r = a.leg.local_addr().unwrap();
        d.hears_of(&[r]);
        d.tick().await;
        // Past the link's 100 ms, and past the end of the anchor's try.
        t.talk(30).await;
        assert!(!t.parts(anchor).0.tries(), "its try ended");
        for e in &mut t.ends {
            e.age(46);
            e.tick().await;
        }
    }
    let nobody_tries = |t: &Two| t.ends.iter().all(|e| e.bq.in_flight.is_empty());
    t.until("the dial ends", nobody_tries).await;
    let (a, d) = t.parts(anchor);
    d.tick().await;
    asked += a.said().0;
    println!("anchor {anchor}: asked {asked}, dialled {}", d.links());
    assert_eq!((asked, d.said().0), (2, 0), "the third death begins a wait");
    assert_eq!(d.links(), 1, "the same address waits a minute");
    for e in &t.ends {
        assert_eq!(e.was_on, [DERP], "it stayed");
    }

    t.cut.iter().for_each(|c| c.store(false, Relaxed));
    let t0 = Instant::now();
    t.until("/derp carries again", Two::hears).await;
    println!("anchor {anchor}: back after {:?}", t0.elapsed());
    let links = [t.ends[0].links(), t.ends[1].links()];
    for e in &mut t.ends {
        e.said();
        e.tick().await;
        e.age(30);
        e.tick().await;
        assert_eq!((e.said().0, &e.was_on[..]), (0, &[DERP][..]));
    }
    assert_eq!(links, [t.ends[0].links(), t.ends[1].links()]);
}

/// A pair whose `/derp` carries has no part in it, with the peer's address in the netmap or
/// without: no request, no list, no link, and the same carrier.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_whose_derp_carries_sees_nothing_of_it() {
    all_at_once([0, 1].map(|anchor| move || derp_carries_on(anchor))).await;
}

async fn derp_carries_on(anchor: usize) {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(anchor);
    let r = t.ends[anchor].leg.local_addr().unwrap();
    t.parts(anchor).1.hears_of(&[r]);
    for _ in 0..6 {
        t.talk_without_a_gap(5).await;
        for e in &mut t.ends {
            e.age(20);
            let since = e.since();
            e.tick().await;
            assert_eq!(e.since(), since, "the same link");
        }
    }
    for e in &mut t.ends {
        assert_eq!((e.said(), e.links()), ((0, 0), 0));
        assert_eq!(e.was_on, [DERP]);
    }
    t.carries().await;
}

/// The `/derp` link that nobody answers on is not given up while the relay link is tried
/// beside it, not for the traffic it loses and not at its 45 s. It is when the try ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_try_beside_a_mute_link_has_its_whole_time() {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(0);
    t.derp_stops().await;
    t.ends[0].is_ready(Some(true)).await;
    for secs in [20, 26] {
        t.ends[0].age(secs);
        let since = t.ends[0].since();
        for _ in 0..4 {
            t.talk(2).await;
            t.ends[0].tick().await;
            assert_eq!(t.ends[0].since(), since, "it was given up after {secs} s");
        }
    }
    let a = &mut t.ends[0];
    let since = a.since();
    assert!(a.bq.in_flight.contains_key(&a.nid) && a.advertises());
    a.bq.in_flight.clear();
    a.tick().await;
    assert!(a.since() > since, "the next one is there");
}

/// Two addresses of the anchor's are out, and the first is not this pair's: the other one is
/// dialled after 10 s, in the place of the first.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_address_has_its_turn() {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(0);
    t.derp_stops().await;
    let other = leg().await;
    let nobodys = other.local_addr().unwrap();
    let [a, d] = &mut t.ends;
    d.relay.as_mut().unwrap().set_coturn_ips(vec![RELAY]);
    a.is_ready(Some(true)).await;
    d.hears_of(&[nobodys]);
    d.tick().await;
    assert_eq!(d.links(), 1);
    // Each dial has a socket of its own.
    let own: Arc<dyn RelayConn> = leg().await;
    d.relay.as_mut().unwrap().dials_from = Some(own);
    // The anchor's address comes later, and has its turn 10 s after the other one.
    d.hears_of(&[nobodys, a.leg.local_addr().unwrap()]);
    d.tick().await;
    assert_eq!(d.links(), 1, "one at a time");
    let t0 = Instant::now();
    while t.ends[1].links() == 1 {
        assert!(t0.elapsed() < LIMIT, "never");
        t.talk(5).await;
        t.ends[1].tick().await;
    }
    assert!(t0.elapsed() > Duration::from_secs(8), "{:?}", t0.elapsed());
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
}

/// One of the two is a release before this one. Where that is the anchor, the end that dials
/// brings the pair up. Where it is the end that dials, it does when its own `/derp` socket
/// closes, as before, and the anchor waits for it beside `/derp`.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_peer_goes_over_too() {
    all_at_once([true, false].map(|anchor| move || with_an_older_one(anchor))).await;
}

async fn with_an_older_one(anchor_is_old: bool) {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(0);
    t.ends[usize::from(!anchor_is_old)].leaves(false);
    t.derp_stops().await;
    let [a, d] = &mut t.ends;
    a.is_ready(Some(true)).await;
    d.hears_of(&[a.leg.local_addr().unwrap()]);
    d.tick().await;
    if !anchor_is_old {
        assert_eq!(d.links(), 0, "it stays on /derp");
        d.mux.mark_down();
        d.wg.test_carrier(&d.pk).mark_dead();
        d.health().await;
        assert_eq!(d.on(), None);
        d.walk(None).await;
        assert_eq!(d.on(), TURN);
    }
    t.until("both on the relay", |t| t.both_on() == [TURN; 2])
        .await;
    t.carries().await;
}

/// `ROOMLERD_OVERLAY_DERP_MUTE_RELAY=0`: the end that dials stays on `/derp`, as before.
#[tokio::test(flavor = "multi_thread")]
async fn switched_off_it_is_as_before() {
    let mut t = Two::on_derp([true; 2]).await.with_a_dialler(0);
    t.ends.iter_mut().for_each(|e| e.leaves(false));
    t.derp_stops().await;
    let [a, d] = &mut t.ends;
    d.hears_of(&[a.leg.local_addr().unwrap()]);
    for _ in 0..3 {
        d.age(46);
        d.tick().await;
        d.walk(None).await;
    }
    assert_eq!((d.links(), d.on()), (0, DERP));
}

/// The switch goes by the name in the docs, and it needs the one of #5312.
#[test]
fn the_switch_has_the_name_in_the_docs() {
    const VALUE: &str = "DERP_MUTE_RELAY_CELL_EXPECTS";
    if let Ok(on) = std::env::var(VALUE) {
        let (tx, _rx) = mpsc::channel(1);
        let r = RelayCoordinator::new(tx, [1; 32], true, vec![], None);
        assert_eq!(r.leaves_mute_derp, on == "on");
        return;
    }
    for (mute, mbb, on) in [
        ("0", "1", "off"),
        ("1", "1", "on"),
        ("", "1", "on"),
        ("1", "0", "off"),
    ] {
        let name =
            "overlay::runtime::relay_try::tests::mute_derp::the_switch_has_the_name_in_the_docs";
        let mut cell = std::process::Command::new(std::env::current_exe().unwrap());
        cell.args(["--exact", name])
            .env(VALUE, on)
            .env("ROOMLERD_OVERLAY_RELAY_MBB", mbb);
        if mute.is_empty() {
            cell.env_remove("ROOMLERD_OVERLAY_DERP_MUTE_RELAY");
        } else {
            cell.env("ROOMLERD_OVERLAY_DERP_MUTE_RELAY", mute);
        }
        let out = cell.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
    }
}
