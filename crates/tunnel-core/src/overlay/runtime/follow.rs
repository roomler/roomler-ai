// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-139 P1: the demote-follow, make-before-break ("verify, then follow").
//!
//! An unrouted `/derp` frame means the peer MAY have left the carrier we hold
//! it on. A restarting peer sends one without having left, and following it at
//! once tore down a working session on this end: 9 of 10 restarts split a LAN
//! pair for 15.7 s, and an idle pair sat on `/derp` for a whole holdoff. So a
//! follow is a question before it is a move:
//!
//! 1. The carrier that holds the peer stays installed, carrying and answering.
//! 2. It is asked: a forced rekey, which a live path answers in one round trip.
//! 3. Unanswered for [`FOLLOW_PROBE_AFTER`], a `/derp` carrier is built in the
//!    make-before-break probe slot, and it initiates.
//! 4. [`follow_tick`] decides: stay, moved or gone.
//!
//! The invariants, each of which a change here has to keep:
//!
//! - **Nothing goes out over `/derp` while the carrier may still answer.** The
//!   probe is BUILT late, not only quiet: a registered session answers the
//!   peer's own stray initiation, and a peer on an older release that gets a
//!   `/derp` frame past its promote grace follows it, break-before-make.
//! - **A strike is booked only for a direct carrier the peer really left.** The
//!   relayed-instead holdoff keeps direct off for 3 to 15 minutes.
//! - **A follow is about ONE carrier**, named by its [`Installed::since`]. When
//!   something else replaced it, the follow ends with no verdict, so it can
//!   never promote over a carrier it did not ask.
//! - **One probe a peer.** The follow sits in `upgrade_probes`, which every
//!   teardown path already clears. A direct probe always wins the slot.

use super::*;
use std::sync::atomic::Ordering;

/// How often the runtime looks at the follows in flight. It bounds how late a
/// verdict comes after its evidence, and nothing runs while there is none.
pub(super) const FOLLOW_LOOK_EVERY: Duration = Duration::from_millis(100);

/// How long the carrier alone has the question before the `/derp` probe is
/// built. A live path answers in one round trip, so a stray frame is settled
/// before this end sends anything over `/derp`.
const FOLLOW_PROBE_AFTER: Duration = STAMP_PROBE_INITIATE_AFTER;

/// A peer that relays to us again this soon after a `stay` on the same carrier
/// is not asked a second time: the answer proved nothing.
///
/// A path can pass handshakes and drop data. A peer that left such a path for
/// `/derp` still answers the question there, on a shadow probe (#33: an init is
/// always answered from a relay). Then either it stays on `/derp` and this end
/// does not, or its probe latches on our keepalive and takes it BACK, until its
/// health check gives the path up once more. Every new frame would ask and read
/// `stay` again. Before FR-139 the first follow ended that. So the second one
/// goes by the peer's own packets.
const FOLLOW_STAY_MEMORY: Duration = Duration::from_secs(60);

/// A follow in flight: what [`UpgradeProbe`] needs beyond a probe's own fields.
/// The entry's `since` is when the question was asked.
#[derive(Clone)]
pub(super) struct Follow {
    /// [`Installed::since`] of the carrier the question is about.
    incumbent: Instant,
    /// That carrier's tier, for the strike and the log.
    was: DirectTier,
    /// What the `/derp` probe is built from.
    cfg: PeerConfig,
    /// The carrier got the question. Not a relay one, and not a direct one that
    /// answered it within [`FOLLOW_STAY_MEMORY`].
    asked: bool,
    /// The `/derp` probe exists.
    built: bool,
}

/// What one look at a follow found.
struct FollowLook {
    /// Since the question was asked.
    since: Duration,
    /// The carrier is direct. A relay carrier is not asked anything: a
    /// relay-to-relay move splits no pair and books no strike, so a latch is
    /// proof enough.
    direct: bool,
    /// The carrier was asked ([`Follow::asked`]).
    asked: bool,
    /// The carrier answered the forced rekey.
    answered: bool,
    built: bool,
    /// The `/derp` probe's handshake completed: the peer CAN be reached there.
    latched: bool,
    /// An IP packet decrypted on the `/derp` probe: the peer IS there. Only a
    /// peer's active carrier sends payload; two probes that met each other
    /// exchange keepalives.
    payload: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FollowVerdict {
    /// The peer is still on the carrier: drop the probe, book nothing.
    Stay,
    /// The peer left it: promote the probe, and book the strike on a direct tier.
    Moved,
    /// Nothing proved a move: drop the probe, book nothing. The carrier's own
    /// death path decides.
    Gone,
    /// Build the `/derp` probe now.
    Build,
    Wait,
}

/// The verdict, first match wins. Pure.
fn follow_tick(l: &FollowLook) -> FollowVerdict {
    // A direct carrier that was not asked again is left for the peer's packets
    // alone. Two ends that never moved can latch each other's probes.
    let latch_is_proof = !l.direct || (l.asked && l.since > MAJOR_POKE_DEADLINE);
    if l.asked && l.answered {
        FollowVerdict::Stay
    } else if l.payload || (l.latched && latch_is_proof) {
        FollowVerdict::Moved
    } else if l.since >= STAMP_PROBE_DEADLINE {
        FollowVerdict::Gone
    } else if !l.built && (!l.asked || l.since >= FOLLOW_PROBE_AFTER) {
        FollowVerdict::Build
    } else {
        FollowVerdict::Wait
    }
}

impl OverlayRuntime {
    /// Start a follow for a peer held on an established carrier: ask a direct
    /// carrier whether the peer is still there, or go straight to the `/derp`
    /// probe for a relay one. The caller has run the follow's gates.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_follow(
        &self,
        nid: ObjectId,
        cfg: PeerConfig,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
    ) {
        let Some(e) = by_node.get(&nid) else {
            return;
        };
        let asked = e.is_direct
            && e.follow_stayed
                .is_none_or(|t| t.elapsed() >= FOLLOW_STAY_MEMORY);
        debug!(
            peer = %nid, was = ?e.tier, asked,
            "overlay relay: a /derp frame from a peer held on another carrier — asking before following (FR-139)"
        );
        upgrade_probes.insert(
            nid,
            UpgradeProbe {
                pubkey: e.pubkey,
                overlay_ip: e.overlay_ip,
                dst: SocketAddr::from(([0, 0, 0, 0], 0)),
                tier: DirectTier::Relay,
                since: Instant::now(),
                initiated: true,
                local: None,
                follow: Some(Follow {
                    incumbent: e.since,
                    was: e.tier,
                    cfg,
                    asked,
                    built: false,
                }),
            },
        );
        if asked {
            wg.poke_handshake(&e.pubkey);
        } else {
            self.drive_follows(wg, by_node, relay, tun, upgrade_probes, relay_bq)
                .await;
        }
    }

    /// Look at every follow in flight and act on its verdict. Returns whether a
    /// pair moved, so that the caller re-reconciles and republishes.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn drive_follows(
        &self,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
    ) -> bool {
        let now = Instant::now();
        let following: Vec<ObjectId> = upgrade_probes
            .iter()
            .filter(|(_, p)| p.follow.is_some())
            .map(|(nid, _)| *nid)
            .collect();
        let mut moved = false;
        for nid in following {
            let Some(p) = upgrade_probes.get_mut(&nid) else {
                continue;
            };
            let Some(f) = p.follow.as_mut() else {
                continue;
            };
            let pk = p.pubkey;
            // The carrier asked, as it stands. With NONE installed (its own
            // death path took it) a latch is enough, as over a relay carrier:
            // there is nothing left to protect, and that path booked its own
            // evidence.
            let direct = match by_node.get(&nid) {
                Some(e) if e.since == f.incumbent => e.is_direct,
                None => false,
                Some(_) => {
                    debug!(peer = %nid, "overlay relay: follow ended — the carrier it asked about was replaced");
                    if f.built {
                        wg.drop_direct_probe(&pk).await;
                    }
                    upgrade_probes.remove(&nid);
                    continue;
                }
            };
            let look = FollowLook {
                since: now.saturating_duration_since(p.since),
                direct,
                asked: direct && f.asked,
                answered: direct && wg.peer_initiator_hs_answered(&pk, p.since),
                built: f.built,
                latched: f.built && wg.probe_handshake_done(&pk) == Some(true),
                payload: f.built && wg.probe_saw_payload(&pk),
            };
            let was = f.was;
            // From the question to each answer, by the receive path's stamps.
            let poke_ms = look
                .answered
                .then(|| wg.peer_initiator_hs_age(&pk))
                .flatten()
                .map(|age| look.since.saturating_sub(age).as_millis() as u64);
            let probe_ms = wg
                .probe_handshake_latency_ms(&pk, p.since)
                .filter(|_| f.built);
            match follow_tick(&look) {
                FollowVerdict::Wait => continue,
                FollowVerdict::Build => {
                    // `None` (the mux is down, or the peer cannot speak DERP) is
                    // asked again on the next look, until the deadline.
                    let Some(link) = relay
                        .as_mut()
                        .and_then(|r| r.follow_probe_to_derp(nid, f.cfg.clone()))
                    else {
                        continue;
                    };
                    f.built = true;
                    if let Some((conn, dst)) = &link.relay_parts {
                        p.local = conn.local_addr().ok();
                        p.dst = *dst;
                    }
                    wg.start_relay_probe(pk, link.overlay_ip, link.carrier, Duration::ZERO)
                        .await;
                    continue;
                }
                FollowVerdict::Stay => {
                    if f.built {
                        wg.drop_direct_probe(&pk).await;
                    }
                    if let Some(e) = by_node.get_mut(&nid) {
                        e.follow_stayed = Some(now);
                    }
                    crate::evidence::FOLLOW_STAY.fetch_add(1, Ordering::Relaxed);
                    info!(
                        peer = %nid, ?was, verdict = "stay", poke_ms, probe_ms,
                        "overlay relay: follow verdict — the peer still answers on the carrier we hold it on"
                    );
                }
                FollowVerdict::Gone => {
                    wg.drop_direct_probe(&pk).await;
                    crate::evidence::FOLLOW_GONE.fetch_add(1, Ordering::Relaxed);
                    info!(
                        peer = %nid, ?was, verdict = "gone", poke_ms, probe_ms,
                        "overlay relay: follow verdict — nothing proved that the peer moved; the carrier's own checks decide"
                    );
                }
                FollowVerdict::Moved => {
                    if wg.promote_direct_probe(&pk) {
                        // As a stamp probe's promotion: a build still in flight
                        // was for the carrier the peer left, and so is the
                        // relay state.
                        relay_bq.invalidate(&nid);
                        if let Some(r) = relay.as_mut() {
                            r.commit_stamp_derp(nid);
                        }
                        // #29: suppress the tier the peer left, or make-before-
                        // break re-promotes it and the pair flaps.
                        if direct {
                            let mbb = crate::overlay::direct::make_before_break_enabled();
                            self.shadow(|s| s.mon.on_peer_relayed_instead(&nid, was, mbb, now));
                        }
                        self.shadow(|s| s.mon.on_installed(&nid, DirectTier::Relay, now));
                        by_node.insert(
                            nid,
                            Installed {
                                initiated: true,
                                hs_done: true,
                                carrier_local: p.local,
                                carrier_dst: Some(p.dst),
                                relay_kind: Some(RelayKind::Derp),
                                relay_local: p.local,
                                relay_dst: Some(p.dst),
                                ..Installed::base(pk, p.overlay_ip, DirectTier::Relay, now)
                            },
                        );
                        tun.add_peer_route(p.overlay_ip).await.ok();
                        moved = true;
                        crate::evidence::FOLLOW_MOVED.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            peer = %nid, ?was, verdict = "moved", poke_ms, probe_ms,
                            payload = look.payload,
                            "overlay relay: follow verdict — the peer left the carrier we held it on; the pair is on /derp now (make-before-break)"
                        );
                    }
                }
            }
            upgrade_probes.remove(&nid);
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{MockTun, synthetic_ipv4, test_netmap_peer, test_relay_bq};
    use super::*;
    use crate::overlay::wg::test_genuine_init;
    use std::sync::atomic::AtomicUsize;

    const IP_A: Ipv4Addr = Ipv4Addr::new(100, 65, 9, 1);
    const IP_B: Ipv4Addr = Ipv4Addr::new(100, 65, 9, 2);

    /// Two nodes with real WireGuard sessions: A, the peer, and B, whose follow
    /// is under test. Their `/derp` muxes are bridged as the relay does it, and
    /// `derp_sent` counts what B put on `/derp`.
    struct Pair {
        rt: OverlayRuntime,
        b: WgDevice,
        a: WgDevice,
        /// A's identity, and B's, as public keys.
        pk_a: [u8; 32],
        pk_b: [u8; 32],
        kp_a: WgKeypair,
        mux_a: Arc<DerpMux>,
        mux_b: Arc<DerpMux>,
        sock_a: Arc<UdpSocket>,
        sock_b: Arc<UdpSocket>,
        relay: Option<RelayCoordinator>,
        nid: ObjectId,
        peers: HashMap<ObjectId, NetmapPeer>,
        by_node: HashMap<ObjectId, Installed>,
        probes: HashMap<ObjectId, UpgradeProbe>,
        bq: RelayBuildQueue,
        cooldown: HashMap<ObjectId, Instant>,
        tun: Arc<dyn TunIo>,
        derp_sent: Arc<AtomicUsize>,
        /// What reached B's TUN.
        b_got: mpsc::Receiver<Vec<u8>>,
        _a_got: mpsc::Receiver<Vec<u8>>,
    }

    /// `from`'s outbound frames `[dst || payload]` arrive at `to` as
    /// `[src || payload]`.
    fn bridge(
        mut out: mpsc::Receiver<crate::transport::derp::OutboundFrame>,
        from: [u8; 32],
        to: Arc<DerpMux>,
        sent: Option<Arc<AtomicUsize>>,
    ) {
        tokio::spawn(async move {
            while let Some((_, frame)) = out.recv().await {
                if let Some(n) = &sent {
                    n.fetch_add(1, Ordering::Relaxed);
                }
                to.deliver(&[&from[..], &frame[32..]].concat());
            }
        });
    }

    impl Pair {
        async fn new() -> Self {
            let (kp_a, kp_b) = (WgKeypair::generate(), WgKeypair::generate());
            let (pk_a, pk_b) = (kp_a.public.to_bytes(), kp_b.public.to_bytes());
            let (mux_a, out_a) = DerpMux::new(pk_a);
            let (mux_b, out_b) = DerpMux::new(pk_b);
            let derp_sent = Arc::new(AtomicUsize::new(0));
            bridge(out_a, pk_a, mux_b.clone(), None);
            bridge(out_b, pk_b, mux_a.clone(), Some(derp_sent.clone()));
            let (tx, _rx) = mpsc::channel::<ClientMsg>(16);
            let (tun_mock, _inj, _del) = MockTun::new();
            let tf: TunFactory = {
                let m = tun_mock.clone();
                Box::new(move |_, _, _| Ok(m.clone() as Arc<dyn TunIo>))
            };
            let mut rt = OverlayRuntime::new_relay(kp_b.clone(), tx.clone(), tf, 1280);
            rt.follow_mbb = true;
            let relay = RelayCoordinator::new(tx, pk_b, true, vec![], Some(mux_b.clone()));
            let (mut a, a_got) = WgDevice::new(kp_a.secret.clone());
            let (mut b, b_got) = WgDevice::new(kp_b.secret.clone());
            let sock_a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let sock_b = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            a.ensure_direct_demux(sock_a.clone());
            b.ensure_direct_demux(sock_b.clone());
            let nid = ObjectId::from_bytes([13, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            Self {
                rt,
                b,
                a,
                pk_a,
                pk_b,
                mux_a,
                mux_b,
                sock_a,
                sock_b,
                relay: Some(relay),
                nid,
                peers: HashMap::from([(nid, test_netmap_peer(nid, IP_A, &kp_a))]),
                kp_a,
                by_node: HashMap::new(),
                probes: HashMap::new(),
                bq: test_relay_bq(),
                cooldown: HashMap::new(),
                tun: tun_mock,
                derp_sent,
                b_got,
                _a_got: a_got,
            }
        }

        /// B holds A on an established LAN carrier older than the promote
        /// grace. `live`: A answers on it; otherwise its frames go nowhere.
        async fn b_holds_a_on_lan(&mut self, live: bool) {
            let dst = if live {
                self.sock_a.local_addr().unwrap()
            } else {
                "127.0.0.1:9".parse().unwrap()
            };
            if live {
                let back = self.sock_b.local_addr().unwrap();
                self.a
                    .add_direct_peer(self.sock_a.clone(), self.pk_b, IP_B, back, false)
                    .await;
            }
            self.b
                .add_direct_peer(self.sock_b.clone(), self.pk_a, IP_A, dst, live)
                .await;
            if live {
                for _ in 0..200 {
                    if self.b.peer_handshake_done(&self.pk_a) == Some(true) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } else {
                self.b.test_latch_handshake_done(&self.pk_a);
            }
            assert_eq!(self.b.peer_handshake_done(&self.pk_a), Some(true));
            self.by_node.insert(
                self.nid,
                Installed::base(self.pk_a, IP_A, DirectTier::Lan, old()),
            );
        }

        /// B holds A on an established TURN carrier that reaches nobody.
        fn b_holds_a_on_turn(&mut self) {
            let conn = DerpMux::new([7; 32]).0.conn_for(self.pk_a);
            let dst = conn.synth_peer();
            self.b
                .add_peer(self.pk_a, IP_A, Carrier::relay(Arc::new(conn), dst), false);
            self.b.test_latch_handshake_done(&self.pk_a);
            self.by_node.insert(
                self.nid,
                Installed {
                    relay_kind: Some(RelayKind::Turn),
                    ..Installed::base(self.pk_a, IP_A, DirectTier::Relay, old())
                },
            );
        }

        /// A really is on `/derp`: that is its active carrier for B.
        fn a_is_on_derp(&mut self) {
            let conn = self.mux_a.conn_for(self.pk_b);
            let dst = conn.synth_peer();
            self.a
                .add_peer(self.pk_b, IP_B, Carrier::relay(Arc::new(conn), dst), false);
        }

        /// The signal: an unrouted `/derp` frame from A.
        async fn stray_frame(&mut self) -> bool {
            self.rt
                .demote_follow(
                    self.pk_a,
                    &mut self.b,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    &mut self.cooldown,
                )
                .await
        }

        async fn look(&mut self) -> bool {
            self.rt
                .drive_follows(
                    &mut self.b,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &mut self.probes,
                    &mut self.bq,
                )
                .await
        }

        /// Look until the follow settles; how long it took, and whether the
        /// pair moved. `a_talks`: A sends B a packet before every look.
        async fn settle(&mut self, a_talks: bool) -> (Duration, bool) {
            let t0 = Instant::now();
            let mut moved = false;
            while !self.probes.is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(10), "never settled");
                if a_talks {
                    let pkt = synthetic_ipv4(IP_A, IP_B, b"over");
                    self.a.send_ip_packet(&pkt).await;
                }
                moved |= self.look().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            (t0.elapsed(), moved)
        }

        fn kind(&self) -> Option<RelayKind> {
            self.by_node[&self.nid].relay_kind
        }

        /// The strikes on A's LAN tier, and whether LAN may be tried now.
        fn lan(&self) -> (u32, bool) {
            let s = self.rt.path_shadow.lock().unwrap();
            let now = Instant::now();
            (
                s.mon.strikes(&self.nid, DirectTier::Lan),
                s.mon.eligible(&self.nid, DirectTier::Lan, now),
            )
        }
    }

    /// Installed longer ago than the promote grace.
    fn old() -> Instant {
        Instant::now() - PROMOTE_FOLLOW_GRACE - Duration::from_secs(1)
    }

    /// AC1, AC2: the restart's stray frame. The peer is on the LAN and answers
    /// there, so the pair stays, nothing is booked, and B says nothing on
    /// `/derp`. With the switch off this is the split P0 measured.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stray_frame_leaves_a_live_direct_pair_alone() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(true).await;
        let since = p.by_node[&p.nid].since;

        assert!(
            !p.stray_frame().await,
            "a frame alone must not move the pair"
        );
        assert!(
            p.by_node[&p.nid].is_direct,
            "the LAN carrier stays installed"
        );
        let (took, moved) = p.settle(false).await;
        assert!(!moved);
        assert!(took < FOLLOW_PROBE_AFTER, "one round trip, not {took:?}");
        let e = &p.by_node[&p.nid];
        assert!(e.is_direct && e.since == since, "the same carrier");
        assert_eq!(p.lan(), (0, true), "no strike, no holdoff");
        assert_eq!(p.derp_sent.load(Ordering::Relaxed), 0, "nothing on /derp");

        // And the session still carries what the peer sends.
        let pkt = synthetic_ipv4(IP_A, IP_B, b"still here");
        assert!(p.a.send_ip_packet(&pkt).await);
        let got = tokio::time::timeout(Duration::from_secs(5), p.b_got.recv()).await;
        assert_eq!(got.unwrap().unwrap(), pkt);

        // The next frame inside the cooldown asks nothing.
        assert!(!p.stray_frame().await);
        assert!(p.probes.is_empty());
    }

    /// AC3: a peer that left is followed, with a strike, on its first packet.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_left_is_followed_on_its_first_packet() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        assert!(!p.stray_frame().await);
        let (took, moved) = p.settle(true).await;
        assert!(moved);
        assert!(
            took >= FOLLOW_PROBE_AFTER && took < MAJOR_POKE_DEADLINE,
            "took {took:?}"
        );
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false), "a strike and the holdoff");
        assert!(p.b.probe_count() == 0 && p.b.peer_count() == 1);
    }

    /// AC3, idle: with no packet to go by, the unanswered question decides.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_peer_that_left_is_followed_at_the_deadline() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        assert!(!p.stray_frame().await);
        let (took, moved) = p.settle(false).await;
        assert!(moved);
        assert!(
            took >= MAJOR_POKE_DEADLINE && took < Duration::from_secs(4),
            "took {took:?}"
        );
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false));
    }

    /// Neither path answers: the probe goes, the carrier and its record stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_follow_nobody_answers_books_nothing() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        assert!(!p.stray_frame().await);
        p.probes.get_mut(&p.nid).unwrap().since -= FOLLOW_PROBE_AFTER;
        assert!(!p.look().await);
        assert_eq!(p.b.probe_count(), 1, "the way out is ready");
        p.probes.get_mut(&p.nid).unwrap().since -= STAMP_PROBE_DEADLINE;
        assert!(!p.look().await);
        assert!(p.probes.is_empty() && p.b.probe_count() == 0);
        assert!(p.by_node[&p.nid].is_direct);
        assert_eq!(p.lan(), (0, true));
    }

    /// §3.4: a TURN pair keeps TURN until `/derp` is proven, and books no strike.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_pair_follows_without_a_gap() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_turn();
        assert!(!p.stray_frame().await);
        assert_eq!(p.b.probe_count(), 1, "the probe goes out at once");
        assert_eq!(p.kind(), Some(RelayKind::Turn), "and TURN carries the pair");
        p.a_is_on_derp();
        p.probes.clear();
        p.cooldown.clear();
        assert!(!p.stray_frame().await);
        let (took, moved) = p.settle(false).await;
        assert!(moved && took < MAJOR_POKE_DEADLINE, "took {took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (0, true));
    }

    /// A LAN that passes handshakes and drops data. The peer left it and answers
    /// the question there all the same, on a shadow probe. That buys one `stay`,
    /// not one a frame: the next follow goes by the peer's packets.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_relays_again_after_a_stay_is_followed() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(true).await;
        p.a_is_on_derp();
        let back = p.sock_b.local_addr().unwrap();
        p.a.start_direct_probe(p.sock_a.clone(), p.pk_b, IP_B, back, false)
            .await;
        assert!(!p.stray_frame().await);
        let (_, moved) = p.settle(true).await;
        assert!(!moved && p.by_node[&p.nid].is_direct, "it answered: stay");

        p.cooldown.clear();
        assert!(!p.stray_frame().await);
        let (took, moved) = p.settle(true).await;
        assert!(moved, "it kept relaying: the answer proved nothing");
        assert!(took < MAJOR_POKE_DEADLINE, "took {took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false), "a strike and the holdoff");
    }

    /// A follow is about ONE carrier: replaced, it ends without a verdict.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_carrier_ends_its_follow() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        assert!(!p.stray_frame().await);
        p.probes.get_mut(&p.nid).unwrap().since -= FOLLOW_PROBE_AFTER;
        p.look().await;
        assert_eq!(p.b.probe_count(), 1);
        let fresh = Instant::now();
        p.by_node.get_mut(&p.nid).unwrap().since = fresh;
        assert!(!p.look().await);
        assert!(p.probes.is_empty() && p.b.probe_count() == 0);
        assert_eq!(p.by_node[&p.nid].since, fresh);
        assert_eq!(p.lan(), (0, true));
    }

    /// The peer coming back on the LAN beats the follow, and takes its slot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_init_takes_the_slot_of_a_follow() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_turn();
        assert!(!p.stray_frame().await);
        assert!(p.probes[&p.nid].follow.is_some() && p.b.probe_count() == 1);
        let inb = crate::overlay::wg::DirectInbound {
            src: p.sock_a.local_addr().unwrap(),
            sock: p.sock_b.clone(),
            packet: test_genuine_init(&p.kp_a.secret, p.pk_b),
        };
        p.rt.handle_direct_inbound(
            &mut p.b,
            &mut p.by_node,
            &mut p.relay,
            &p.tun,
            &p.peers,
            &mut p.probes,
            &mut p.bq,
            inb,
        )
        .await;
        let slot = &p.probes[&p.nid];
        assert!(slot.follow.is_none() && slot.tier == DirectTier::Lan);
        assert_eq!(p.b.probe_count(), 1);
        assert_eq!(p.kind(), Some(RelayKind::Turn));
        assert!(p.mux_b.is_alive());
    }

    fn look(since_ms: u64) -> FollowLook {
        FollowLook {
            since: Duration::from_millis(since_ms),
            direct: true,
            asked: true,
            answered: false,
            built: since_ms >= 500,
            latched: false,
            payload: false,
        }
    }

    /// The spec's table (FR-139 §3.3), row by row and in its order.
    #[test]
    fn a_direct_carrier_is_asked_before_it_is_left() {
        use FollowVerdict::*;
        // Nothing over /derp while the carrier may still answer.
        assert_eq!(follow_tick(&look(0)), Wait);
        assert_eq!(follow_tick(&look(499)), Wait);
        let unbuilt = |since_ms| FollowLook {
            built: false,
            ..look(since_ms)
        };
        assert_eq!(follow_tick(&unbuilt(500)), Build);
        assert_eq!(follow_tick(&unbuilt(14_999)), Build, "asked until the end");

        // Stay wins over everything, at any time.
        for ms in [1, 600, 1_900, 14_000, 20_000] {
            let l = FollowLook {
                answered: true,
                latched: true,
                payload: true,
                ..look(ms)
            };
            assert_eq!(follow_tick(&l), Stay, "at {ms} ms");
        }

        // A latch says the peer CAN be reached there, not that it left.
        let latched = |ms| FollowLook {
            latched: true,
            ..look(ms)
        };
        assert_eq!(follow_tick(&latched(600)), Wait);
        assert_eq!(follow_tick(&latched(2_000)), Wait);
        assert_eq!(follow_tick(&latched(2_001)), Moved);
        // Payload says it is there: no wait for the poke's deadline.
        let payload = FollowLook {
            payload: true,
            ..latched(600)
        };
        assert_eq!(follow_tick(&payload), Moved);

        // Neither answered.
        assert_eq!(follow_tick(&look(14_999)), Wait);
        assert_eq!(follow_tick(&look(15_000)), Gone);
        assert_eq!(follow_tick(&unbuilt(15_000)), Gone);
    }

    /// Not asked again: the probe goes out at once, and only the peer's packets
    /// move the pair. A latch alone never does, or two ends that both stayed
    /// would follow each other.
    #[test]
    fn a_carrier_that_just_answered_is_left_for_packets_only() {
        use FollowVerdict::*;
        let again = |ms, built, latched, payload| FollowLook {
            asked: false,
            answered: true,
            built,
            latched,
            payload,
            ..look(ms)
        };
        assert_eq!(follow_tick(&again(0, false, false, false)), Build);
        assert_eq!(follow_tick(&again(40, true, true, false)), Wait);
        assert_eq!(follow_tick(&again(14_999, true, true, false)), Wait);
        assert_eq!(follow_tick(&again(40, true, true, true)), Moved);
        assert_eq!(follow_tick(&again(15_000, true, true, false)), Gone);
    }

    /// §3.4: a relay carrier is not asked; the probe goes out at once and its
    /// latch is the proof.
    #[test]
    fn a_relay_carrier_is_left_on_the_latch() {
        use FollowVerdict::*;
        let relay = |ms, built, latched| FollowLook {
            direct: false,
            asked: false,
            built,
            latched,
            ..look(ms)
        };
        assert_eq!(follow_tick(&relay(0, false, false)), Build);
        assert_eq!(follow_tick(&relay(40, true, false)), Wait);
        assert_eq!(follow_tick(&relay(80, true, true)), Moved);
        assert_eq!(follow_tick(&relay(15_000, true, false)), Gone);
    }
}
