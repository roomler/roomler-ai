// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3618: the first echo after one end's restart. The other end has nothing of its own to
//! send, so what it does about the restart is what the first `/derp` frame made it do.

use super::*;

mod pin;

/// Before this the echo is answered. WireGuard asks again after 5 s, so half of that tells
/// the two apart, on a loaded machine too. The lab reads the issue's own second.
const SOON: Duration = Duration::from_millis(2500);

impl End {
    /// Its daemon starts anew: it holds nothing, and its first walk puts the peer on the
    /// `/derp` floor. An `older` one asks there once, if it has the smaller key.
    async fn restarts(&mut self, older: bool) {
        self.wg.remove_peer(&self.pk).await;
        self.by_node.clear();
        self.probes.clear();
        self.bq.in_flight.clear();
        self.cooldown.clear();
        let r = self.relay.as_mut().unwrap();
        r.forget(&self.nid);
        if older {
            let cfg = peer_config_from_netmap(&self.peers[&self.nid]).unwrap();
            let link = r.build_floor(self.nid, &cfg).expect("/derp is up");
            self.install(link).await;
        } else {
            self.walk(None).await;
        }
        assert_eq!(self.on(), Some(RelayKind::Derp));
    }

    async fn install(&mut self, link: ReadyLink) {
        self.rt
            .install_built(&mut self.wg, &mut self.by_node, &self.tun, link, None)
            .await;
    }

    /// `look`, of an older release where it says so: that one follows a `/derp` frame off a
    /// relay with a direct probe beside it as this one does, and asks nothing.
    async fn look_as(&mut self, older: bool) {
        while older && let Ok(ev) = self.frames.try_recv() {
            if ev == MuxEvent::Unrouted(self.pk) && self.on() != Some(RelayKind::Derp) {
                let cfg = peer_config_from_netmap(&self.peers[&self.nid]).unwrap();
                let r = self.relay.as_mut().unwrap();
                let link = r.follow_peer_to_derp(self.nid, cfg).expect("/derp is up");
                self.install(link).await;
            }
        }
        self.look().await;
    }

    async fn says(&self, what: &[u8]) {
        let i = usize::from(self.wg.public().to_bytes() > self.pk);
        let packet = synthetic_ipv4(IP[i], IP[1 - i], what);
        self.wg.send_ip_packet(&packet).await;
    }

    /// `by` goes by: the link it is on gets older, and [`DERP_FOLLOW_COOLDOWN`] runs out.
    fn ages(&mut self, by: Duration) {
        self.by_node.get_mut(&self.nid).unwrap().since -= by;
        self.cooldown.values_mut().for_each(|until| *until -= by);
    }

    /// What came in since the last look, without the IP header. Not `talk`'s pings.
    fn heard(&mut self) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| self.got.try_recv().ok())
            .map(|p| p[20..].to_vec())
            .filter(|p| p != b"ping")
            .collect()
    }
}

impl Two {
    /// Both ends hold each other on a TURN link, for longer than a fresh one is asked, and
    /// the end that stays has a direct probe out to the other one, as at every join. When
    /// they had just gone over, `/derp` brought each end one more frame of the other's, and
    /// it asked about that: the machine decides whether a real one is late, so here one is.
    async fn on_turn_with_a_probe(stays: usize) -> Self {
        let mut t = Self::on_derp([true; 2]).await;
        for e in &mut t.ends {
            e.is_ready(None).await;
        }
        t.both_go_over().await;
        for e in &mut t.ends {
            e.derp_frame(e.pk).await;
            assert!(e.cooldown.contains_key(&e.nid));
        }
        t.agree("on the relay").await;
        for e in &mut t.ends {
            e.ages(PROMOTE_FOLLOW_GRACE * 2);
            e.heard();
        }
        let e = &mut t.ends[stays];
        e.walk_on_a_lan().await;
        assert!(e.probes.contains_key(&e.nid) && e.wg.probe_carrier_is_direct(&e.pk));
        assert_eq!(t.both_on(), [Some(RelayKind::Turn); 2]);
        t
    }

    /// The end `up` sends one echo and the other one answers it. How long that took.
    async fn echo(&mut self, up: usize, older: Option<usize>, what: &str) -> Duration {
        self.ends[up].says(b"echo").await;
        self.is_answered(up, older, what).await
    }

    async fn is_answered(&mut self, up: usize, older: Option<usize>, what: &str) -> Duration {
        let t0 = Instant::now();
        let mut echoes = 0;
        loop {
            assert!(t0.elapsed() < LIMIT, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
            for (i, e) in self.ends.iter_mut().enumerate() {
                e.look_as(older == Some(i)).await;
            }
            for p in self.ends[1 - up].heard() {
                assert_eq!(p, b"echo");
                echoes += 1;
                self.ends[1 - up].says(b"answer").await;
            }
            if !self.ends[up].heard().is_empty() {
                assert_eq!(echoes, 1, "{what}: once");
                return t0.elapsed();
            }
        }
    }
}

/// One end of a TURN pair restarts. Its first `/derp` frame, a question, makes the other
/// end follow it to `/derp` at once, and finds no session there. Either end may have the
/// smaller key, and either may be on an older release.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_echo_after_a_turn_ends_restart_waits_for_no_repeat() {
    let _env = direct::MBB_ENV.lock().await;
    let rows = [0, 1].into_iter().flat_map(|up| {
        let older = [None, Some(up), Some(1 - up)];
        older.map(|o| move || the_echo_comes_soon(up, o))
    });
    all_at_once(rows).await;
}

async fn the_echo_comes_soon(up: usize, older: Option<usize>) {
    let what = format!("{up} restarts, {older:?} is older");
    let mut t = Two::on_turn_with_a_probe(1 - up).await;
    t.ends[up].restarts(older == Some(up)).await;
    let took = t.echo(up, older, &what).await;
    println!("{what}: {took:?}");
    assert!(took < SOON, "{what}: {took:?}");
    assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2], "{what}");
}

/// `/derp` is up a moment after the floor, and what was queued for longer than 100 ms is not
/// sent then (FR-18). The question is asked again, whichever end asks.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_from_before_derp_was_up_is_asked_again() {
    let _env = direct::MBB_ENV.lock().await;
    all_at_once([0, 1].map(|up| move || derp_is_up_late(up))).await;
}

/// `/derp` takes nothing from the end `up`, for 200 ms.
fn derp_comes_later(t: &Two, up: usize) {
    let cut = t.cut[up].clone();
    cut.store(true, Relaxed);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cut.store(false, Relaxed);
    });
}

async fn derp_is_up_late(up: usize) {
    let mut t = Two::on_turn_with_a_probe(1 - up).await;
    derp_comes_later(&t, up);
    t.ends[up].restarts(false).await;
    let took = t.echo(up, None, "late").await;
    println!("{up} restarts, /derp is up late: {took:?}");
    assert!(took < SOON, "{up}: {took:?}");
}

/// One end of a pair asks, the one with the smaller key, and that one asks again on its
/// floor. The other one says nothing there, however long nobody answers.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_end_whose_turn_it_is_asks_again() {
    let _env = direct::MBB_ENV.lock().await;
    all_at_once([0, 1].map(|up| move || asks_again(up))).await;
}

async fn asks_again(up: usize) {
    let mut t = Two::on_derp([true; 2]).await;
    let far = &mut t.ends[1 - up];
    far.wg.remove_peer(&far.pk).await;
    far.by_node.clear();
    t.ends[up].restarts(false).await;
    // What a floor sends when it is built.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let frames = async |t: &mut Two, wait: u64| {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let far = &mut t.ends[1 - up];
        std::iter::from_fn(|| far.frames.try_recv().ok()).count()
    };
    assert!(
        frames(&mut t, 0).await > 0,
        "the far end has no route for it"
    );
    let again = frames(&mut t, 2000).await;
    assert_eq!(again, [3, 0][up], "{up} is on its floor");
}

/// An end says "up" while its direct way still proves itself. What an application sends in
/// that moment waits on the `/derp` floor for a session that never comes: the peer holds
/// the pair on the direct way. It goes out there, once and in order.
#[tokio::test(flavor = "multi_thread")]
async fn what_waits_on_the_floor_goes_out_on_the_direct_way() {
    let _env = direct::MBB_ENV.lock().await;
    let mut t = Two::born([true; 2]).await;
    t.cut.iter().for_each(|c| c.store(true, Relaxed));
    let [a, b] = &mut t.ends;
    let (at_a, at_b) = (sock().await, sock().await);
    a.wg.ensure_direct_demux(at_a.clone());
    b.wg.ensure_direct_demux(at_b.clone());
    let mut dials = a.wg.take_direct_events().unwrap();
    let said: Vec<Vec<u8>> = (0..5).map(|i| format!("echo {i}").into_bytes()).collect();
    for p in &said {
        a.says(p).await;
    }
    assert_eq!(a.on(), Some(RelayKind::Derp));

    let to = at_a.local_addr().unwrap();
    b.wg.start_direct_probe(at_b, b.pk, IP[0], to, true).await;
    let dial = tokio::time::timeout(LIMIT, dials.recv()).await;
    let dial = dial.expect("it is dialled").unwrap();
    a.rt.handle_direct_inbound(
        &mut a.wg,
        &mut a.by_node,
        &mut a.relay,
        &a.tun,
        &a.peers,
        &mut a.probes,
        &mut a.bq,
        dial,
    )
    .await;
    let mut got = Vec::new();
    let t0 = Instant::now();
    while got.len() < said.len() && t0.elapsed() < SOON * 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if a.on().is_some() {
            assert!(got.is_empty() && b.heard().is_empty(), "on a probe");
        }
        a.look().await;
        got.extend(b.heard());
    }
    assert!(a.by_node[&a.nid].is_direct, "its direct way is in use");
    assert_eq!(got, said);
    a.says(b"the next one").await;
    let next = tokio::time::timeout(LIMIT, b.got.recv()).await;
    assert_eq!(next.unwrap().unwrap()[20..], *b"the next one");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(b.heard().is_empty(), "nothing comes twice");
}

async fn sock() -> Arc<UdpSocket> {
    Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
}
