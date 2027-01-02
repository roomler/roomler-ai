// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5312: a relay link is tried BESIDE the `/derp` link that carries the pair.
//!
//! "Ready" is this end's word. The end that owns the TURN address (the anchor) is ready
//! when its allocation is, long before anybody dials it, and where both ends are on
//! their `/derp` floor nobody does. The link took `/derp`'s place all the same, and the
//! pair was dark until the peer's next `/derp` frame brought it back: 5 s with traffic,
//! up to 25 s without. So a relay link is a question before it is a move:
//!
//! 1. The `/derp` link stays installed, carrying and answering.
//! 2. The relay link meets the peer as it always did (QUIC over TURN, up to 90 s), or it
//!    has its raw carrier only.
//! 3. That goes into the make-before-break probe slot, and the peer's WireGuard
//!    handshake on it moves the pair. QUIC alone does not: coturn lets in by IP address,
//!    so another device behind the peer's NAT can complete it.
//! 4. Unanswered, it ends, and the pair rests on `/derp`. Nothing is booked against the
//!    peer or the path.
//!
//! The regrade of an established `/derp` link ([`OverlayRuntime::regrade_beside`]) is made
//! the same way.
//!
//! The invariants, each of which a change here has to keep:
//!
//! - **The direct path comes first.** A direct probe takes the slot at once, and the try
//!   ends ([`OverlayRuntime::yield_to_direct`]). While a direct one has it, the try waits.
//! - **A `/derp` link that does not carry holds nothing.** The relay link goes in at once
//!   for a peer without one, and [`RelayTry::derp_mute`] after it was ready where the
//!   `/derp` socket is down. One that is up and brought no answer yet: see below.
//! - **One try a link.** Its slot in [`RelayBuildQueue`] is taken from the moment the
//!   link is ready until the try ends, whatever ends it, and it starts no other. Only a
//!   regrade asks for a new link, 10 min after the last at the soonest.
//! - **The peer goes over a moment later than this end.** Its `/derp` frames in between
//!   are asked about on the new link before this end follows them back
//!   ([`Installed::fresh_from_derp`]).
//!
//! # A `/derp` link that nobody answers on (#5321)
//!
//! It is up at this end and reaches nobody, because the peer's `/derp` is down. It is given
//! up after 45 s, and the next one takes its place in the same moment. A walk that builds a
//! relay link only for a peer without a carrier never came to that pair, and the end that
//! dials the peer's relay address stayed where it was. So such a link is no carrier
//! ([`OverlayRuntime::try_beside_a_mute_derp`], each 5 s tick):
//!
//! - After [`RelayTry::derp_mute`] without an answer, or when a `/derp` link that carried
//!   goes silent, the relay link is made beside it: dialled, where this end dials, and else
//!   completed when the peer's address comes.
//! - It moves the pair only on the peer's handshake, however long `/derp` has been silent
//!   ([`ReadyLink::beside_only`]). Where TURN is stopped too the pair stays where it is, and
//!   when `/derp` comes back it is there. At a start the roles are still settling: an end
//!   that dials in the end has an address of its own at first, and would wait on it for a
//!   minute, where nobody dials it.
//! - The `/derp` link is not given up while the try beside it runs: the next one would be
//!   the same, and the try would end with it.
//! - A dial costs the server nothing. The same address is dialled again after 60 s to
//!   5 min, a new one at once. A relay is asked for no sooner than before
//!   ([`RelayCoordinator::note_refresh_context`]).
//! - A pair whose `/derp` link was answered has no part in any of it, nor has one that the
//!   server pins to `/derp`.

use super::*;

/// How soon a try looks again for a free probe slot.
const SLOT_AGAIN: Duration = Duration::from_secs(1);

/// How a relay link is tried beside `/derp`: the switch, and what it waits for. In the
/// runtime, so that a cell need not wait a minute and a half.
pub(super) struct RelayTry {
    /// [`relay_mbb_enabled`](direct::relay_mbb_enabled), read once at construction. Off:
    /// a relay link takes `/derp`'s place at once.
    pub(super) on: bool,
    /// How long the link waits to be met.
    pub(super) window: Duration,
    /// How long after the link was ready a `/derp` link without an answer holds its place.
    pub(super) derp_mute: Duration,
}

impl RelayTry {
    pub(super) fn from_env() -> Self {
        Self {
            on: direct::relay_mbb_enabled(),
            window: QUIC_UPGRADE_DEADLINE,
            derp_mute: MUTE_RELAY_AFTER,
        }
    }
}

/// Does this link go over QUIC? The rule and its reasons: `install_ready`.
pub(super) fn wants_quic(link: &ReadyLink) -> bool {
    link.relay_parts.is_some()
        && link.relay_kind == RelayKind::Turn
        && (link.single_relay.is_some() || (overlay_quic_enabled() && link.supports_quic))
}

/// Send `report` to the runtime's own queue, `after` from now. Never from the loop
/// itself: it is the queue's reader.
pub(super) fn report_after(after: Duration, report: BuiltRelay, tx: &mpsc::Sender<BuiltRelay>) {
    let tx = tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        // Receiver dropped ⇒ runtime exited; the build is moot.
        let _ = tx.send(report).await;
    });
}

impl OverlayRuntime {
    /// Does the peer's `/derp` link hold its place against a relay link that was ready at
    /// `ready`? While it is answered and its socket is `derp_up`, yes. Otherwise it has
    /// [`RelayTry::derp_mute`] from there: at a pair's birth it is often a few
    /// milliseconds old. One that had that long before the link was ready holds nothing.
    /// Against a link that is `beside_only` one that nobody answered yet holds its place
    /// all the same.
    pub(super) fn derp_holds(
        &self,
        wg: &WgDevice,
        by_node: &HashMap<ObjectId, Installed>,
        nid: &ObjectId,
        ready: Instant,
        derp_up: bool,
        beside_only: bool,
    ) -> bool {
        let on_derp = |e: &&Installed| e.relay_kind == Some(RelayKind::Derp);
        let Some(e) = by_node.get(nid).filter(on_derp) else {
            return false;
        };
        if !self.relay_try.on || wg.peer_carrier_dead(&e.pubkey) != Some(false) {
            return false;
        }
        let answered = wg.peer_handshake_done(&e.pubkey) == Some(true);
        let mute = self.relay_try.derp_mute;
        ((answered || beside_only) && derp_up)
            || (ready.elapsed() < mute
                && (answered || ready.saturating_duration_since(e.since) < mute))
    }

    /// The first half of a try, in place of [`open_relay_link`](Self::open_relay_link):
    /// the datagram that opens our side of the relay. The monitor is told of no install.
    pub(super) async fn open_beside(
        &self,
        by_node: &mut HashMap<ObjectId, Installed>,
        link: &ReadyLink,
    ) {
        if let Some((conn, dst)) = &link.relay_parts {
            if let Some(e) = by_node.get_mut(&link.node_id) {
                e.trying = Some((conn.local_addr().ok(), *dst));
            }
            let _ = crate::overlay::wg::assert_relay_permission(conn, *dst, "beside-derp").await;
        }
        info!(
            peer = %link.node_id, kind = link.relay_kind.as_str(),
            "overlay relay: trying the relay link beside /derp — /derp carries the pair until the peer answers on it"
        );
    }

    /// Look at `/derp` again [`RelayTry::derp_mute`] after the link was ready.
    pub(super) fn overdue_later(
        &self,
        epoch: u64,
        link: &ReadyLink,
        ready: Instant,
        tx: &mpsc::Sender<BuiltRelay>,
    ) {
        let overdue = BuiltRelay {
            epoch,
            link: link.clone(),
            ready,
            what: Built::Overdue,
        };
        report_after(self.relay_try.derp_mute, overdue, tx);
    }

    /// rc.211 — act on a report of an off-loop build. One that is stale (the peer was
    /// removed, went direct, or its build was superseded) is dropped; the next
    /// netmap/sweep tick re-coordinates cleanly. Returns whether the pair's carrier
    /// changed, so that the caller re-reconciles and republishes.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn settle_built(
        &self,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
        built: BuiltRelay,
    ) -> bool {
        let nid = built.link.node_id;
        if relay_bq.in_flight.get(&nid) != Some(&built.epoch) || !current_peers.contains_key(&nid) {
            relay_bq.take_if_current(&nid, built.epoch);
            debug!(peer = %nid, "overlay: dropping stale off-loop carrier build (peer removed/superseded mid-build)");
            return false;
        }
        let on_derp = by_node
            .get(&nid)
            .is_some_and(|e| e.relay_kind == Some(RelayKind::Derp));
        let derp_up = relay.as_ref().is_some_and(|r| r.derp_is_up(&nid));
        let only = built.link.beside_only;
        let holds = self.derp_holds(wg, by_node, &nid, built.ready, derp_up, only);
        match built.what {
            Built::Carrier(_)
                if holds
                    && (upgrade_probes.contains_key(&nid)
                        || wg.has_direct_probe(&built.link.public_key)) =>
            {
                report_after(SLOT_AGAIN, built, &relay_bq.tx);
                false
            }
            Built::Carrier(quic) if holds => {
                self.try_beside(wg, upgrade_probes, built.link, quic).await;
                false
            }
            Built::Carrier(quic) => {
                relay_bq.invalidate(&nid);
                if let Some(r) = relay.as_mut() {
                    r.regrade_done(&nid);
                }
                self.install_built(wg, by_node, tun, built.link, quic).await;
                true
            }
            Built::Overdue if holds || !on_derp => false,
            Built::Overdue => {
                warn!(
                    peer = %nid, derp_up, waited_ms = built.ready.elapsed().as_millis() as u64,
                    "overlay relay: /derp brings no answer from the peer — going over to the relay link that was tried beside it"
                );
                if let Some(r) = relay.as_mut() {
                    r.regrade_done(&nid);
                }
                if upgrade_probes.get(&nid).is_some_and(|p| p.beside.is_some())
                    && let Some(p) = upgrade_probes.remove(&nid)
                {
                    self.go_over(nid, p, false, wg, by_node, tun, current_peers, relay_bq)
                        .await;
                } else {
                    // Its rendezvous goes on, and its end is reported.
                    if !wants_quic(&built.link) {
                        relay_bq.invalidate(&nid);
                    }
                    self.install_built(wg, by_node, tun, built.link, None).await;
                }
                true
            }
            Built::Unanswered => {
                relay_bq.invalidate(&nid);
                if on_derp {
                    let why = "nobody met it";
                    self.end_beside(&nid, why, true, by_node, relay.as_mut(), relay_bq);
                }
                false
            }
        }
    }

    /// A regrade off an established `/derp` link, from its beginning to the moment its relay
    /// link is ready, one look a walk. That link is tried beside `/derp` like any other, and
    /// where none comes the pair has lost nothing. Returns whether it is at it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn regrade_beside(
        &self,
        nid: ObjectId,
        cfg: &PeerConfig,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        tun: &Arc<dyn TunIo>,
        relay: &mut Option<RelayCoordinator>,
        relay_bq: &mut RelayBuildQueue,
        now: Instant,
    ) -> bool {
        let Some(r) = relay.as_mut() else {
            return false;
        };
        if relay_bq.in_flight.contains_key(&nid) {
            return false; // its link is being tried
        }
        let link = if r.is_regrading(&nid) {
            match r.regrade_look(nid, cfg, now).await {
                Ok(link) => link,
                Err(why) => {
                    info!(peer = %nid, why, "overlay relay: the regrade off /derp ended — the pair stays on /derp");
                    return false;
                }
            }
        } else if r.derp_regrade_due(&nid, cfg, now) {
            info!(
                peer = %nid,
                "overlay relay: DERP no longer the best tier for this pair (srflx settled since it was built) — making the better link beside it"
            );
            r.begin_regrade(nid, cfg, now).await
        } else {
            return false;
        };
        if let Some(link) = link {
            self.install_ready(wg, by_node, tun, link, relay_bq).await;
        }
        true
    }

    /// #5321 — one look a tick at the pairs on a `/derp` link that nobody answers on: each
    /// that has had its time gets its relay link tried beside it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn try_beside_a_mute_derp(
        &self,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
    ) {
        let Some(r) = relay
            .as_mut()
            .filter(|r| self.relay_try.on && r.leaves_mute_derp)
        else {
            return;
        };
        let now = Instant::now();
        let unanswered: Vec<(ObjectId, [u8; 32], Instant)> = by_node
            .iter()
            .filter(|(_, e)| {
                e.relay_kind == Some(RelayKind::Derp)
                    && wg.peer_handshake_done(&e.pubkey) == Some(false)
            })
            .map(|(nid, e)| (*nid, e.pubkey, e.since))
            .collect();
        for (nid, pk, since) in unanswered {
            if now.saturating_duration_since(since) >= self.relay_try.derp_mute {
                r.note_derp_mute(nid);
            }
            if !r.is_derp_mute(&nid) || wg.probe_handshake_done(&pk) == Some(true) {
                continue; // it has time left, or the peer has just answered on a better link
            }
            // One that the server calls gone is not dialled.
            let Some(cfg) = current_peers.get(&nid).and_then(peer_config_from_netmap) else {
                continue;
            };
            let tries = relay_bq.in_flight.contains_key(&nid);
            let pinned = r.forced_derp_active(&nid);
            let link = r.link_of_a_mute(nid, &cfg, tries, now).await;
            if pinned && !r.forced_derp_active(&nid) {
                // It told the server of the pin, whose copy the monitor has too.
                self.shadow(|s| s.mon.on_forced_derp(&nid, Duration::ZERO, now));
            }
            let Some(link) = link else {
                continue;
            };
            if tries {
                // It takes the place of the one that runs.
                relay_bq.invalidate(&nid);
                if upgrade_probes.get(&nid).is_some_and(|p| p.beside.is_some()) {
                    upgrade_probes.remove(&nid);
                    wg.drop_direct_probe(&pk).await;
                }
            }
            self.install_ready(wg, by_node, tun, link, relay_bq).await;
        }
    }

    /// Put what became of the link into the probe slot. The end with the smaller key asks
    /// first, as on every relay carrier; the other one asks too, in case that was lost.
    async fn try_beside(
        &self,
        wg: &mut WgDevice,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        link: ReadyLink,
        quic: Option<Arc<Carrier>>,
    ) {
        let (local, dst) = match &link.relay_parts {
            Some((conn, dst)) => (conn.local_addr().ok(), *dst),
            None => (None, SocketAddr::from(([0, 0, 0, 0], 0))),
        };
        let after = if self.keypair.public.to_bytes() < link.public_key {
            Duration::ZERO
        } else {
            STAMP_PROBE_INITIATE_AFTER
        };
        let carrier = quic.unwrap_or(link.carrier);
        wg.start_relay_probe(link.public_key, link.overlay_ip, carrier, after)
            .await;
        upgrade_probes.insert(
            link.node_id,
            UpgradeProbe {
                pubkey: link.public_key,
                overlay_ip: link.overlay_ip,
                dst,
                tier: DirectTier::Relay,
                since: Instant::now(),
                initiated: true,
                local,
                follow: None,
                beside: Some(link.relay_kind),
            },
        );
    }

    /// Look at every try that has the probe slot: over it goes at the peer's handshake,
    /// and at a relay carrier's own handshake deadline it ends.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn drive_beside(
        &self,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
        cause: SweepCause,
    ) {
        let tried: Vec<ObjectId> = upgrade_probes
            .iter()
            .filter(|(_, p)| p.beside.is_some())
            .map(|(nid, _)| *nid)
            .collect();
        for nid in tried {
            let p = &upgrade_probes[&nid];
            let pk = p.pubkey;
            let beside_derp = by_node
                .get(&nid)
                .is_some_and(|e| e.relay_kind == Some(RelayKind::Derp));
            let answered = match wg.probe_handshake_done(&pk) {
                Some(answered) if beside_derp => answered,
                // The `/derp` link went, and what took it down ended the try with it.
                _ => {
                    wg.drop_direct_probe(&pk).await;
                    upgrade_probes.remove(&nid);
                    continue;
                }
            };
            if answered && let Some(p) = upgrade_probes.remove(&nid) {
                info!(
                    peer = %nid, probe_ms = p.since.elapsed().as_millis() as u64,
                    via = cause.as_str(),
                    "overlay relay: the peer answered on the relay link — the pair moved off /derp onto it (make-before-break: /derp carried it until now)"
                );
                if let Some(r) = relay.as_mut() {
                    r.regrade_done(&nid);
                }
                self.go_over(nid, p, true, wg, by_node, tun, current_peers, relay_bq)
                    .await;
            } else if upgrade_probes[&nid].since.elapsed() >= RELAY_HANDSHAKE_DEADLINE {
                wg.drop_direct_probe(&pk).await;
                upgrade_probes.remove(&nid);
                let why = "what met it is not the peer, or cannot answer";
                self.end_beside(&nid, why, true, by_node, relay.as_mut(), relay_bq);
            }
        }
    }

    /// The relay link that has the probe slot takes `/derp`'s place. `answered`: the peer
    /// shook hands on it; otherwise `/derp` does not carry, and this end goes ahead.
    #[allow(clippy::too_many_arguments)]
    async fn go_over(
        &self,
        nid: ObjectId,
        p: UpgradeProbe,
        answered: bool,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        relay_bq: &mut RelayBuildQueue,
    ) {
        relay_bq.invalidate(&nid);
        if !wg.promote_direct_probe(&p.pubkey) {
            return;
        }
        let now = Instant::now();
        self.shadow(|s| s.mon.on_installed(&nid, DirectTier::Relay, now));
        // As `install_built` records a relay link.
        by_node.insert(
            nid,
            Installed {
                initiated: true,
                hs_done: answered,
                carrier_local: p.local,
                carrier_dst: Some(p.dst),
                relay_kind: p.beside,
                relay_local: p.local,
                relay_dst: Some(p.dst),
                over_derp: answered,
                ..Installed::base(p.pubkey, p.overlay_ip, DirectTier::Relay, now)
            },
        );
        tun.add_peer_route(p.overlay_ip).await.ok();
        self.keep_subnets(wg, tun, nid, p.pubkey, current_peers)
            .await;
    }

    /// A try ended without the peer's answer: the pair rests on `/derp`, and its slot is
    /// free. No death, no strike: `/derp` carried it all along, and that nobody dialled an
    /// address says nothing of the path to it.
    fn end_beside(
        &self,
        nid: &ObjectId,
        why: &'static str,
        failed: bool,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: Option<&mut RelayCoordinator>,
        relay_bq: &mut RelayBuildQueue,
    ) {
        relay_bq.invalidate(nid);
        if let Some(e) = by_node.get_mut(nid) {
            e.trying = None;
        }
        if let Some(r) = relay {
            r.beside_lost(nid, failed.then_some(why));
            if !failed {
                r.dial_cut(nid, Instant::now());
            }
        }
        info!(
            peer = %nid, why,
            "overlay relay: the relay link tried beside /derp ended without the peer's answer — the pair stays on /derp"
        );
    }

    /// A direct probe is about to start for `nid`: a try that has the slot gives way.
    pub(super) async fn yield_to_direct(
        &self,
        nid: &ObjectId,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
    ) {
        if upgrade_probes.get(nid).is_some_and(|p| p.beside.is_some())
            && let Some(p) = upgrade_probes.remove(nid)
        {
            wg.drop_direct_probe(&p.pubkey).await;
            let why = "a direct path is tried, and that comes first";
            self.end_beside(nid, why, false, by_node, relay.as_mut(), relay_bq);
        }
    }

    /// The server pins the pair to `/derp`: a try ends, met or not, and so does a regrade
    /// that has no link yet.
    pub(super) async fn end_try_for_pin(
        &self,
        nid: &ObjectId,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut RelayCoordinator,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
    ) {
        let on_derp = by_node
            .get(nid)
            .is_some_and(|e| e.relay_kind == Some(RelayKind::Derp));
        let at_it = relay_bq.in_flight.contains_key(nid) || relay.is_regrading(nid);
        if !self.relay_try.on || !on_derp || !at_it {
            if self.relay_try.on {
                // The rendezvous of the relay link that the pin takes down could bring the
                // pair back from `/derp`.
                relay_bq.invalidate(nid);
            }
            return;
        }
        if upgrade_probes.get(nid).is_some_and(|p| p.beside.is_some())
            && let Some(p) = upgrade_probes.remove(nid)
        {
            wg.drop_direct_probe(&p.pubkey).await;
        }
        let why = "the server pinned the pair to /derp";
        self.end_beside(nid, why, false, by_node, Some(relay), relay_bq);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{MockTun, synthetic_ipv4, test_netmap_peer};
    use super::*;
    use crate::overlay::wg::test_genuine_init;
    use crate::transport::derp::MuxEvent;
    use crate::transport::one_reader::OneReader;
    use crate::transport::relay::{RelayConn, UdpRelayConn};
    use futures::future::join_all;
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

    mod mute_derp;

    const IP: [Ipv4Addr; 2] = [Ipv4Addr::new(100, 64, 0, 1), Ipv4Addr::new(100, 64, 0, 2)];

    /// How long the link of a cell that waits for its end waits to be met.
    const SHORT: Duration = Duration::from_millis(300);

    /// How long a cell waits for what has to come: longer than a loaded machine needs.
    const LIMIT: Duration = Duration::from_secs(30);

    /// This many looks in a row without a packet are a gap. A look is one ping each way and
    /// 20 ms: a machine that stands still for a second loses no look.
    const GAP: u32 = 35;

    /// The same for a pair with an older peer, which leaves `/derp` before it has another
    /// link.
    const GAP_OLD: u32 = 150;

    /// The relay's public address. Behind it every port is one of loopback's.
    const RELAY: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));

    /// An end's address on the relay. Of what it sends, the relay loses the WireGuard
    /// messages whose type (1 a question, 2 its answer, 4 data) is a bit of `lose`.
    struct Leg {
        sock: UdpRelayConn,
        lose: AtomicU8,
    }

    #[async_trait]
    impl RelayConn for Leg {
        async fn send_to(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
            let kind = buf.first().map_or(0, |b| b & 7);
            if self.lose.load(Relaxed) & (1 << kind) != 0 {
                return Ok(buf.len());
            }
            let behind = SocketAddr::from((Ipv4Addr::LOCALHOST, dst.port()));
            self.sock.send_to(buf, behind).await
        }
        async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            let (n, from) = self.sock.recv_from(buf).await?;
            Ok((n, SocketAddr::new(RELAY, from.port())))
        }
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(SocketAddr::new(RELAY, self.sock.local_addr()?.port()))
        }
    }

    /// One end of a pair: its runtime's state, and what its loop reads.
    struct End {
        rt: OverlayRuntime,
        wg: WgDevice,
        relay: Option<RelayCoordinator>,
        by_node: HashMap<ObjectId, Installed>,
        probes: HashMap<ObjectId, UpgradeProbe>,
        bq: RelayBuildQueue,
        built: mpsc::Receiver<BuiltRelay>,
        cooldown: HashMap<ObjectId, Instant>,
        tun: Arc<dyn TunIo>,
        mux: Arc<DerpMux>,
        frames: mpsc::Receiver<MuxEvent>,
        got: mpsc::Receiver<Vec<u8>>,
        to_server: mpsc::Receiver<ClientMsg>,
        leg: Arc<Leg>,
        keys: WgKeypair,
        /// The peer, as this end knows it.
        nid: ObjectId,
        pk: [u8; 32],
        peers: HashMap<ObjectId, NetmapPeer>,
        /// Every relay carrier it has been on.
        was_on: Vec<Option<RelayKind>>,
    }

    impl End {
        fn on(&self) -> Option<RelayKind> {
            self.by_node.get(&self.nid).and_then(|e| e.relay_kind)
        }

        fn since(&self) -> Instant {
            self.by_node[&self.nid].since
        }

        async fn walk(&mut self, ctx: Option<&DirectCtx>) {
            let peers: Vec<NetmapPeer> = self.peers.values().cloned().collect();
            self.rt
                .install_peers(
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &peers,
                    ctx,
                    &mut self.probes,
                    &mut self.bq,
                    "test",
                )
                .await;
        }

        /// The walk of an end that shares a LAN with its peer, and dials it there.
        async fn walk_on_a_lan(&mut self) {
            let np = self.peers.get_mut(&self.nid).unwrap();
            np.lan_endpoints = vec!["10.1.2.7:41000".into()];
            let me = Ipv4Addr::new(10, 1, 2, 9);
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let ctx = DirectCtx {
                socks: vec![(me, sock)],
                my_ips: vec![me],
                wide_lans: vec![],
                endpoints: vec![],
                public_sock: None,
                punch: None,
                my_nat: None,
            };
            self.walk(Some(&ctx)).await;
        }

        async fn health(&mut self) {
            self.rt
                .sweep_carrier_health(
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &mut HashMap::new(),
                    &mut self.bq,
                    &self.peers,
                    ForcedPoke::No,
                )
                .await;
        }

        async fn sweep_probes(&mut self, cause: SweepCause) {
            self.rt
                .sweep_upgrade_probes(
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    cause,
                )
                .await;
        }

        async fn settle(&mut self, built: BuiltRelay) {
            self.rt
                .settle_built(
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    built,
                )
                .await;
        }

        /// A frame of the peer's came over `/derp`, where this end does not have it.
        async fn derp_frame(&mut self, pk: [u8; 32]) {
            self.rt
                .demote_follow(
                    pk,
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    &mut self.cooldown,
                )
                .await;
        }

        /// What the loop's arms do with what has come in.
        async fn look(&mut self) {
            while let Ok(ev) = self.frames.try_recv() {
                if let MuxEvent::Unrouted(pk) = ev {
                    self.derp_frame(pk).await;
                }
            }
            self.rt
                .start_owed_follows(
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    &mut self.cooldown,
                )
                .await;
            self.rt
                .drive_follows(
                    &mut self.wg,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                )
                .await;
            while let Ok(built) = self.built.try_recv() {
                self.settle(built).await;
            }
            self.sweep_probes(SweepCause::Latch).await;
            if self.was_on.last() != Some(&self.on()) {
                self.was_on.push(self.on());
            }
        }

        /// This end's allocation is there, and with it the link. `quic`: it is a single
        /// relay's, which goes over QUIC, and whether this end serves there.
        async fn is_ready(&mut self, quic: Option<bool>) {
            self.is_ready_at(quic, self.leg.clone()).await;
        }

        /// The same, at the allocation `at`.
        async fn is_ready_at(&mut self, quic: Option<bool>, at: Arc<dyn RelayConn>) {
            let r = self.relay.as_mut().unwrap();
            let asked = r.grant_accept(self.nid, vec![], "pair".into());
            assert!(asked.is_some(), "it asked for a relay");
            let link = r.commit_alloc(self.nid, at).await;
            let mut link = link.expect("the peer's address is known");
            link.single_relay = quic;
            self.rt
                .install_ready(
                    &mut self.wg,
                    &mut self.by_node,
                    &self.tun,
                    link,
                    &mut self.bq,
                )
                .await;
            self.look().await;
        }

        /// The link it is on is dead, and `/derp` is down. It asks for a relay again.
        async fn loses_its_link(&mut self) {
            self.mux.mark_down();
            self.wg.test_carrier(&self.pk).mark_dead();
            self.health().await;
            assert_eq!(self.on(), None);
        }

        fn on_quic(&self) -> bool {
            self.on() == Some(RelayKind::Turn)
                && matches!(*self.wg.test_carrier(&self.pk), Carrier::QuicRelay { .. })
        }

        /// Is anything of a try left at this end?
        fn tries(&self) -> bool {
            self.bq.in_flight.contains_key(&self.nid)
                || self.probes.values().any(|p| p.beside.is_some())
                || self.by_node.values().any(|e| e.trying.is_some())
                || self.advertises()
        }

        /// The walk's look at a regrade, `later` from now.
        async fn regrade_look(&mut self, later: Duration) {
            let cfg = peer_config_from_netmap(&self.peers[&self.nid]).unwrap();
            self.rt
                .maybe_regrade_derp(
                    self.nid,
                    &cfg,
                    &self.pk,
                    &mut self.wg,
                    &mut self.by_node,
                    &self.tun,
                    &mut self.relay,
                    &mut self.bq,
                    &mut self.probes,
                    Instant::now() + later,
                )
                .await;
        }

        fn regrades(&self) -> bool {
            self.relay.as_ref().unwrap().is_regrading(&self.nid)
        }

        /// Would the walk make the pair a better link, `secs` from now?
        fn is_due(&mut self, secs: u64) -> bool {
            let cfg = peer_config_from_netmap(&self.peers[&self.nid]).unwrap();
            let at = Instant::now() + Duration::from_secs(secs);
            let r = self.relay.as_mut().unwrap();
            r.derp_regrade_due(&self.nid, &cfg, at)
        }

        fn advertises(&self) -> bool {
            let own = self.leg.local_addr().unwrap().to_string();
            self.relay.as_ref().unwrap().all_endpoints().contains(&own)
        }

        /// What it told the server since the last look: relay requests, and lists of its
        /// own addresses.
        fn said(&mut self) -> (usize, usize) {
            let all: Vec<_> = std::iter::from_fn(|| self.to_server.try_recv().ok()).collect();
            let n = |f: fn(&ClientMsg) -> bool| all.iter().filter(|m| f(m)).count();
            (
                n(|m| matches!(m, ClientMsg::OverlayRelayRequest { .. })),
                n(|m| matches!(m, ClientMsg::OverlayEndpoints { .. })),
            )
        }
    }

    /// Two ends on their `/derp` floor, each with an address on one relay. The first has
    /// the smaller key: on a relay it asks for the handshake.
    struct Two {
        ends: [End; 2],
        /// The way over `/derp` from each end is cut.
        cut: [Arc<AtomicBool>; 2],
        /// For how many looks each end has heard nothing.
        quiet: [u32; 2],
    }

    impl Two {
        /// `new`: this release, or one that lets a relay link take `/derp`'s place at once.
        async fn on_derp(new: [bool; 2]) -> Self {
            let mut t = Self::born(new).await;
            t.until("/derp carries", Self::hears).await;
            for e in &mut t.ends {
                assert_eq!(e.on(), Some(RelayKind::Derp));
                assert_eq!(e.said(), (1, 0), "a floored pair asks for a relay once");
            }
            t
        }

        /// The same two, established on `/derp` by a pin of the server's that has run out:
        /// a relay is their better tier again.
        async fn after_a_pin(new: [bool; 2]) -> Self {
            let mut t = Self::on_derp(new).await;
            for e in &mut t.ends {
                let r = e.relay.as_mut().unwrap();
                let link = r.force_derp(e.nid, Duration::from_millis(1), None);
                let link = link.expect("it was being coordinated");
                e.rt.install_ready(&mut e.wg, &mut e.by_node, &e.tun, link, &mut e.bq)
                    .await;
            }
            t.talk(1).await;
            t.until("/derp carries again", Self::hears).await;
            for e in &mut t.ends {
                assert_eq!(e.on(), Some(RelayKind::Derp));
                e.said();
            }
            t
        }

        /// Both ends shook hands on what they are on, and the last look brought each a ping.
        fn hears(&self) -> bool {
            let done = |e: &End| e.wg.peer_handshake_done(&e.pk) == Some(true);
            self.quiet == [0; 2] && self.ends.iter().all(done)
        }

        /// The same, a moment after both ends' first walk.
        async fn born(new: [bool; 2]) -> Self {
            Self::made(new, false).await
        }

        /// The same. `cut`: `/derp` takes nothing, from the first frame on.
        async fn made(new: [bool; 2], cut: bool) -> Self {
            let mut keys = [WgKeypair::generate(), WgKeypair::generate()];
            keys.sort_by_key(|k| k.public.to_bytes());
            let [a, b] = &keys;
            let legs = [leg().await, leg().await];
            let (mut ends, mut outs) = (Vec::new(), Vec::new());
            for (i, (us, them)) in [(a, b), (b, a)].into_iter().enumerate() {
                let nid = ObjectId::from_bytes([53, 12, i as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                let (tx, to_server) = mpsc::channel::<ClientMsg>(64);
                let (tun, _inj, _del) = MockTun::new();
                let tf: TunFactory = {
                    let tun = tun.clone();
                    Box::new(move |_, _, _| Ok(tun.clone() as Arc<dyn TunIo>))
                };
                let mut rt = OverlayRuntime::new_relay(us.clone(), tx.clone(), tf, 1280);
                rt.follow_mbb = true;
                rt.relay_try.on = new[i];
                rt.relay_try.window = LIMIT;
                let own = us.public.to_bytes();
                let (mux, out) = DerpMux::new(own);
                let (sink, frames) = mpsc::channel(DerpMux::EVENT_SINK_DEPTH);
                mux.set_event_sink(sink);
                let (wg, got) = WgDevice::new(us.secret.clone());
                let (tx_built, built) = mpsc::channel(16);
                let mut np = test_netmap_peer(nid, IP[1 - i], them);
                np.endpoints = vec![legs[1 - i].local_addr().unwrap().to_string()];
                outs.push((own, out));
                ends.push(End {
                    rt,
                    wg,
                    relay: Some(RelayCoordinator::new(
                        tx,
                        own,
                        true,
                        vec![],
                        Some(mux.clone()),
                    )),
                    by_node: HashMap::new(),
                    probes: HashMap::new(),
                    bq: RelayBuildQueue::new(tx_built),
                    built,
                    cooldown: HashMap::new(),
                    tun,
                    mux,
                    frames,
                    got,
                    to_server,
                    leg: legs[i].clone(),
                    keys: us.clone(),
                    nid,
                    pk: them.public.to_bytes(),
                    peers: HashMap::from([(nid, np)]),
                    was_on: Vec::new(),
                });
            }
            let cut = [(); 2].map(|()| Arc::new(AtomicBool::new(cut)));
            for (i, (from, mut out)) in outs.into_iter().enumerate() {
                let (to, cut) = (ends[1 - i].mux.clone(), cut[i].clone());
                tokio::spawn(async move {
                    while let Some((_, f)) = out.recv().await {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        if !cut.load(Relaxed) {
                            to.deliver(&[&from[..], &f[32..]].concat());
                        }
                    }
                });
            }
            let Ok(mut ends) = <[End; 2]>::try_from(ends) else {
                unreachable!()
            };
            for e in &mut ends {
                e.walk(None).await;
            }
            Self {
                ends,
                cut,
                quiet: [0; 2],
            }
        }

        /// Both ends send to each other for `looks`, and their loops run. The most looks in a
        /// row in which each end heard nothing.
        async fn talk(&mut self, looks: u32) -> [u32; 2] {
            let mut worst = [0; 2];
            for _ in 0..looks {
                for (i, e) in self.ends.iter().enumerate() {
                    let ping = synthetic_ipv4(IP[i], IP[1 - i], b"ping");
                    e.wg.send_ip_packet(&ping).await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                for (i, e) in self.ends.iter_mut().enumerate() {
                    let heard = std::iter::from_fn(|| e.got.try_recv().ok()).count() > 0;
                    self.quiet[i] = if heard { 0 } else { self.quiet[i] + 1 };
                    worst[i] = worst[i].max(self.quiet[i]);
                    e.look().await;
                }
            }
            worst
        }

        /// `talk`, and nobody noticed anything.
        async fn talk_without_a_gap(&mut self, looks: u32) {
            let gaps = self.talk(looks).await;
            assert!(gaps.iter().all(|g| *g < GAP), "a gap: {gaps:?}");
        }

        /// `talk` until it is so. The gaps, as `talk` tells them.
        async fn until(&mut self, what: &str, so: impl Fn(&Self) -> bool) -> [u32; 2] {
            let (t0, mut worst) = (Instant::now(), [0; 2]);
            while !so(self) {
                assert!(
                    t0.elapsed() < LIMIT,
                    "never: {what}, on {:?}",
                    self.both_on()
                );
                let gaps = self.talk(1).await;
                (0..2).for_each(|i| worst[i] = worst[i].max(gaps[i]));
            }
            worst
        }

        /// Both ends go over to the relay, and nobody notices.
        async fn both_go_over(&mut self) {
            let on_turn = |t: &Self| t.both_on() == [Some(RelayKind::Turn); 2];
            let gaps = self.until("both on the relay", on_turn).await;
            assert!(gaps.iter().all(|g| *g < GAP), "a gap: {gaps:?}");
        }

        /// Both ends are on one link, and neither asks whether the other left it.
        fn settled(&self) -> bool {
            let [a, b] = self.both_on();
            let asks = |e: &End| e.probes.values().any(|p| p.follow.is_some());
            a.is_some() && a == b && !self.ends.iter().any(asks)
        }

        /// `talk` until the ends are settled, and stay so for longer than a link waits for
        /// the slot ([`SLOT_AGAIN`]).
        async fn agree(&mut self, what: &str) -> [u32; 2] {
            let (t0, mut worst, mut since, mut looks) = (Instant::now(), [0; 2], None, 0);
            while looks < 20 || since.is_none_or(|t: Instant| t.elapsed() < SLOT_AGAIN * 6 / 5) {
                assert!(
                    t0.elapsed() < LIMIT,
                    "never: {what}, on {:?}",
                    self.both_on()
                );
                let gaps = self.talk(1).await;
                (0..2).for_each(|i| worst[i] = worst[i].max(gaps[i]));
                if self.settled() {
                    since = since.or(Some(Instant::now()));
                    looks += 1;
                } else {
                    (since, looks) = (None, 0);
                }
            }
            worst
        }

        fn both_on(&self) -> [Option<RelayKind>; 2] {
            [self.ends[0].on(), self.ends[1].on()]
        }

        /// The pair is where its packets go, and not over `/derp` any more.
        async fn carries_without_derp(&mut self) {
            assert_eq!(self.both_on(), [Some(RelayKind::Turn); 2]);
            self.cut.iter().for_each(|c| c.store(true, Relaxed));
            self.carries().await;
        }

        /// A ping sent from now on gets through each way, without a gap before it.
        async fn carries(&mut self) {
            self.talk(2).await;
            self.quiet = [1; 2];
            let gaps = self.until("a ping each way", |t| t.quiet == [0; 2]).await;
            assert!(gaps.iter().all(|g| *g < GAP), "a gap: {gaps:?}");
        }
    }

    /// A cell's rows, together. Each is made and kept in a box of its own, one after the
    /// other: a test's thread has 2 MiB of stack.
    async fn all_at_once<F: Future<Output = ()>>(rows: impl IntoIterator<Item = impl Fn() -> F>) {
        join_all(rows.into_iter().map(|row| Box::pin(row()))).await;
    }

    async fn leg() -> Arc<Leg> {
        Arc::new(Leg {
            sock: UdpRelayConn(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            lose: AtomicU8::new(0),
        })
    }

    /// Another device completes QUIC with the first end's address: coturn lets in by IP
    /// address, and it is behind the same one as the peer.
    async fn a_stranger_meets(t: &mut Two) -> Arc<Carrier> {
        let addr = t.ends[0].leg.local_addr().unwrap();
        let dial = Carrier::quic_relay(leg().await, addr, false, 1280 + WG_OVERHEAD, LIMIT);
        let dial = tokio::spawn(dial);
        while !dial.is_finished() {
            t.talk(1).await;
        }
        t.talk(5).await;
        dial.await.unwrap().expect("it is let in")
    }

    /// The first end's own address is ready and nobody dials it, as at every birth where
    /// both ends are on their floor. `/derp` carries the pair all along, on the same
    /// session. The try is one address for its window and one line to the server, and it
    /// is not made again.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_address_that_nobody_dials_leaves_the_pair_on_derp() {
        all_at_once([Some(true), None].map(|quic| move || nobody_dials(quic))).await;
    }

    async fn nobody_dials(quic: Option<bool>) {
        let mut t = Two::on_derp([true; 2]).await;
        let theirs = t.ends[1].leg.local_addr().unwrap();
        let e = &mut t.ends[0];
        let born = e.since();
        e.rt.relay_try.window = SHORT;
        e.is_ready(quic).await;
        assert_eq!(e.on(), Some(RelayKind::Derp), "/derp was given up");
        // Both go into the exit node's exemptions.
        let ours = e.leg.local_addr().ok();
        assert_eq!(e.by_node[&e.nid].trying, Some((ours, theirs)));
        t.talk_without_a_gap(10).await;
        if quic.is_none() {
            let e = &mut t.ends[0];
            let p = e.probes.get_mut(&e.nid).expect("it is asked");
            p.since -= RELAY_HANDSHAKE_DEADLINE;
            e.sweep_probes(SweepCause::Tick).await;
        }
        let gaps = t.until("the try ends", |t| !t.ends[0].tries()).await;
        assert!(gaps.iter().all(|g| *g < GAP), "a gap: {gaps:?}");
        assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2], "{quic:?}");
        // It is no death and no strike, and `/derp`'s own clocks ran on.
        let e = &mut t.ends[0];
        e.health().await;
        let inst = &e.by_node[&e.nid];
        assert!(inst.since == born && inst.last_rx_at > born && inst.bad_sweeps == 0);
        assert!(inst.poke.is_none() && !inst.stalled);
        for tier in [DirectTier::Lan, DirectTier::Public, DirectTier::Srflx] {
            let strikes = e.rt.shadow(|s| s.mon.strikes(&e.nid, tier));
            assert_eq!(strikes, Some(0));
        }
        assert_eq!(e.said(), (0, 1), "one address, advertised once");
        for _ in 0..3 {
            e.walk(None).await;
            e.look().await;
        }
        assert_eq!(e.said(), (0, 0), "and not asked for again");
        assert!(!e.is_due(100_000), "nor is a first try regraded");
        t.carries().await;
    }

    /// Both ends have the link, whichever first: the pair goes over to it on the
    /// handshake, and no packet waits for that.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_peers_answer_moves_the_pair() {
        let rows = [(0, true), (1, true), (0, false), (1, false)];
        all_at_once(rows.map(|(first, quic)| move || the_peer_answers(first, quic))).await;
    }

    async fn the_peer_answers(first: usize, quic: bool) {
        let mut t = Two::on_derp([true; 2]).await;
        t.ends[first].is_ready(quic.then_some(true)).await;
        t.talk_without_a_gap(15).await;
        assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2], "it is asked first");
        t.ends[1 - first].is_ready(quic.then_some(false)).await;
        t.both_go_over().await;
        t.carries_without_derp().await;
        for e in &mut t.ends {
            assert_eq!(e.was_on, [Some(RelayKind::Derp), Some(RelayKind::Turn)]);
            assert!(e.probes.is_empty() && e.bq.in_flight.is_empty());
            assert!(e.advertises(), "its address is in use");
            let since = e.since();
            e.health().await;
            assert_eq!(e.since(), since, "and it is healthy");
        }
    }

    /// QUIC says that somebody met the link, not who.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stranger_on_the_relay_does_not_move_the_pair() {
        let mut t = Two::on_derp([true; 2]).await;
        t.ends[0].is_ready(Some(true)).await;
        let _stranger = a_stranger_meets(&mut t).await;
        let nid = t.ends[0].nid;
        assert_eq!(t.ends[0].probes.len(), 1, "it is asked who it is");
        t.talk_without_a_gap(15).await;
        assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2]);
        t.ends[0].probes.get_mut(&nid).unwrap().since -= RELAY_HANDSHAKE_DEADLINE;
        t.carries().await;
        assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2]);
        assert!(!t.ends[0].tries());
    }

    /// A `/derp` link whose socket went down under it has its time from when the relay link
    /// was ready. So has one that brings no answer, without #5321.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_derp_link_that_does_not_carry_gives_way_after_its_time() {
        let rows = [(Some(true), false), (None, false), (Some(true), true)];
        all_at_once(rows.map(|(quic, down)| move || a_mute_derp_link(quic, down))).await;
    }

    async fn a_mute_derp_link(quic: Option<bool>, down: bool) {
        const MUTE: Duration = Duration::from_millis(600);
        let mut t = if down {
            Two::on_derp([true; 2]).await
        } else {
            let t = Two::born([true; 2]).await;
            t.cut.iter().for_each(|c| c.store(true, Relaxed));
            t
        };
        let e = &mut t.ends[0];
        e.rt.relay_try.derp_mute = MUTE;
        if down {
            e.mux.mark_down();
        } else {
            e.relay.as_mut().unwrap().leaves_mute_derp = false;
        }
        e.by_node.get_mut(&e.nid).unwrap().since = Instant::now();
        let ready = Instant::now();
        e.is_ready(quic).await;
        assert_eq!(e.on(), Some(RelayKind::Derp), "it has its time");
        while e.on() == Some(RelayKind::Derp) {
            assert!(ready.elapsed() < LIMIT, "never: {quic:?} {down}");
            tokio::time::sleep(Duration::from_millis(10)).await;
            e.look().await;
        }
        assert!(ready.elapsed() >= MUTE, "{:?}", ready.elapsed());
        assert_eq!(e.on(), Some(RelayKind::Turn));
        assert_eq!(e.bq.in_flight.len(), usize::from(quic.is_some()));
        // It is no other link than the one that a peer without `/derp` gets at once.
        assert!(!e.by_node[&e.nid].over_derp);
        if quic.is_some() {
            // The handshake that ran beside `/derp` runs on behind the raw carrier.
            t.ends[1].is_ready(Some(false)).await;
            t.until("the peer meets it", |t| t.ends[0].on_quic()).await;
        }
    }

    /// The standing allocation is committed again a second after a link on it died. The
    /// first link's server would wait there for the rest of its time and come back after
    /// each failure: longer than that the second one has the allocation, and a peer that
    /// dials ends on a carrier that both ends have.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rebuilt_pair_has_one_server_on_the_standing_allocation() {
        let mut t = Two::on_derp([true; 2]).await;
        for e in &mut t.ends {
            e.loses_its_link().await;
        }
        let e = &mut t.ends[0];
        let standing = OneReader::over(e.leg.clone());
        e.is_ready_at(Some(true), standing.clone()).await;
        let first = e.bq.tasks[&e.nid].clone();
        tokio::time::sleep(Duration::from_secs(1)).await;
        e.loses_its_link().await;
        e.is_ready_at(Some(true), standing).await;

        let round = QUIC_BUILD_TIMEOUT + QUIC_UPGRADE_RETRY_GAP;
        tokio::time::sleep(round + Duration::from_secs(1)).await;
        let ended = first.is_finished();
        t.ends[1].is_ready(Some(false)).await;
        let both = |t: &Two| t.ends.iter().all(End::on_quic);
        t.until("both on one QUIC carrier", both).await;
        t.carries().await;
        assert!(ended, "the first link's server still waited");
    }

    /// The end that dials: its first link's build is over once the next one dials.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rebuilt_pair_has_one_dialler() {
        let mut t = Two::on_derp([true; 2]).await;
        let e = &mut t.ends[1];
        e.loses_its_link().await;
        e.is_ready(Some(false)).await;
        let first = e.bq.tasks[&e.nid].clone();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!first.is_finished(), "it dials");
        e.loses_its_link().await;
        e.is_ready(Some(false)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(first.is_finished(), "two dial");
        assert!(!e.bq.tasks[&e.nid].is_finished(), "nobody dials");
    }

    /// A peer without a `/derp` link has nothing to stand beside: the relay link goes in
    /// at once. So it does, without #5321, where `/derp` had its time before the link was
    /// ready.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_without_derp_gets_its_relay_link_at_once() {
        let mut t = Two::on_derp([true; 2]).await;
        let e = &mut t.ends[0];
        e.mux.mark_down();
        e.wg.test_carrier(&e.pk).mark_dead();
        e.health().await;
        assert_eq!(e.on(), None);
        e.rt.relay_try.window = SHORT;
        e.is_ready(Some(true)).await;
        assert_eq!(e.on(), Some(RelayKind::Turn));
        assert!(e.bq.in_flight.contains_key(&e.nid));
        let free = |t: &Two| t.ends[0].bq.in_flight.is_empty();
        t.until("a rendezvous that met nobody ends", free).await;
        assert_eq!(t.ends[0].on(), Some(RelayKind::Turn), "the link stays");

        let mut t = Two::born([true; 2]).await;
        let e = &mut t.ends[0];
        e.relay.as_mut().unwrap().leaves_mute_derp = false;
        e.by_node.get_mut(&e.nid).unwrap().since -= MUTE_RELAY_AFTER;
        e.is_ready(Some(true)).await;
        assert_eq!(e.on(), Some(RelayKind::Turn));
        // The server pins the pair: its rendezvous must not bring the relay back later.
        assert!(e.bq.in_flight.contains_key(&e.nid));
        let r = e.relay.as_mut().unwrap();
        let (probes, bq) = (&mut e.probes, &mut e.bq);
        e.rt.end_try_for_pin(&e.nid, &mut e.wg, &mut e.by_node, r, probes, bq)
            .await;
        assert!(e.bq.in_flight.is_empty(), "it is out");
    }

    /// The peer latches later than this end, in either order, and sends over `/derp` until
    /// then. It is asked on the new link, answers there, and nobody goes back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_goes_over_later_pulls_nobody_back() {
        let rows = [1, 0];
        all_at_once(rows.map(|late| move || the_late_one_is_waited_for(late))).await;
    }

    async fn the_late_one_is_waited_for(late: usize) {
        let mut t = Two::on_derp([true; 2]).await;
        let first = 1 - late;
        for e in &mut t.ends {
            e.is_ready(None).await;
        }
        // The late one's own question is lost, and what follows the other's.
        t.ends[late].leg.lose.store(1 << 1, Relaxed);
        t.ends[first].leg.lose.store(1 << 4, Relaxed);
        let over = |t: &Two| t.ends[first].on() == Some(RelayKind::Turn);
        t.until("the first goes over", over).await;
        t.talk(15).await;
        assert_eq!(t.ends[late].on(), Some(RelayKind::Derp), "the late one");
        t.ends[first].leg.lose.store(0, Relaxed);
        t.until("the late one goes over", Two::settled).await;
        t.carries_without_derp().await;
        for e in &t.ends {
            assert_eq!(e.was_on, [Some(RelayKind::Derp), Some(RelayKind::Turn)]);
        }
    }

    /// The peer answered on the new link and went back to `/derp`, as an older release does
    /// on a frame that was still on its way. This end finds out by asking, and follows. The
    /// peer's first question on the relay was still to come, and does not come any more: this
    /// end would take it for the wish to be there, and ask again after 5 s to 10 s only
    /// ([`DERP_FOLLOW_COOLDOWN`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_went_back_is_followed_back() {
        let mut t = fresh_on_the_relay().await;
        // This end did not have to ask yet, so it goes by an answer.
        let nid = t.ends[0].nid;
        t.ends[0].by_node.get_mut(&nid).unwrap().follow_stayed = None;
        let back = &mut t.ends[1];
        let cfg = peer_config_from_netmap(&back.peers[&back.nid]).unwrap();
        let link = back.relay.as_mut().unwrap();
        let link = link.follow_peer_to_derp(back.nid, cfg).unwrap();
        back.rt
            .install_built(&mut back.wg, &mut back.by_node, &back.tun, link, None)
            .await;
        let gaps = t.until("the pair is one again", Two::settled).await;
        assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2]);
        t.carries().await;
        assert!(gaps.iter().all(|g| *g < GAP_OLD), "{gaps:?}");
    }

    /// A pair that went over to the relay a moment ago.
    async fn fresh_on_the_relay() -> Two {
        let mut t = Two::on_derp([true; 2]).await;
        for e in &mut t.ends {
            e.is_ready(None).await;
        }
        t.both_go_over().await;
        t.talk(3).await;
        t.until("nobody asks any more", Two::settled).await;
        t.ends[0].cooldown.clear();
        t
    }

    /// A `/derp` frame of the peer's comes while a direct probe has the slot. It waits for
    /// that one's verdict, here more than 15 s after the pair went over. The peer is asked
    /// all the same, and stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_frame_that_waited_is_asked_about() {
        let _env = direct::MBB_ENV.lock().await;
        let mut t = fresh_on_the_relay().await;
        let e = &mut t.ends[0];
        e.walk_on_a_lan().await;
        assert_eq!(e.probes[&e.nid].tier, DirectTier::Lan);
        e.derp_frame(e.pk).await;
        let inst = e.by_node.get_mut(&e.nid).unwrap();
        assert!(inst.follow_owed && inst.relay_kind == Some(RelayKind::Turn));
        inst.since -= PROMOTE_FOLLOW_GRACE;
        // The peer has not been asked before, so one answer settles it.
        inst.follow_stayed = None;
        e.probes.get_mut(&e.nid).unwrap().since -= LAN_HANDSHAKE_DEADLINE;
        e.sweep_probes(SweepCause::Tick).await;
        e.look().await;
        assert!(e.probes.values().any(|p| p.follow.is_some()), "it is asked");
        t.until("the peer answers", Two::settled).await;
        t.carries().await;
        for e in &t.ends {
            assert_eq!(e.was_on, [Some(RelayKind::Derp), Some(RelayKind::Turn)]);
            assert!(!e.by_node[&e.nid].follow_owed);
        }
    }

    /// `ROOMLERD_OVERLAY_FOLLOW_MBB=0`: nobody is asked, and a link that took `/derp`'s place
    /// a moment ago is left alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_the_question_a_fresh_relay_link_has_its_grace() {
        let mut t = fresh_on_the_relay().await;
        let e = &mut t.ends[0];
        e.rt.follow_mbb = false;
        e.derp_frame(e.pk).await;
        assert_eq!(e.on(), Some(RelayKind::Turn), "within the 15 s");
        e.by_node.get_mut(&e.nid).unwrap().since -= PROMOTE_FOLLOW_GRACE;
        e.derp_frame(e.pk).await;
        assert_eq!(e.on(), Some(RelayKind::Derp), "after them");
    }

    /// The far end is an older release: it leaves `/derp` at once for its link. The ends
    /// agree within a few seconds, whichever of them owns the address and is ready first,
    /// and do not go to and fro.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_peer_and_this_end_agree() {
        let rows = [0, 1, 2, 3, 4, 5, 6, 7];
        all_at_once(rows.map(|i| move || an_older_peer(i & 4 == 0, i & 1, (i >> 1) & 1))).await;
    }

    async fn an_older_peer(quic: bool, old: usize, first: usize) {
        let what = format!("quic {quic}, old {old}, first {first}");
        let mut t = Two::on_derp([old != 0, old != 1]).await;
        let (serves, dials) = (quic.then_some(true), quic.then_some(false));
        t.ends[first].is_ready(serves).await;
        let mut gaps = t.talk(5).await;
        t.ends[1 - first].is_ready(dials).await;
        let more = t.agree(&what).await;
        (0..2).for_each(|i| gaps[i] = gaps[i].max(more[i]));
        let [a, b] = &t.ends;
        println!("{what}: {gaps:?}, {:?} {:?}", a.was_on, b.was_on);
        assert!(t.ends[1 - old].was_on.len() <= 3, "{what}");
        assert!(gaps.iter().all(|g| *g < GAP_OLD), "{what}");
    }

    /// The direct path comes first: this end's own dial, and the peer's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_probe_takes_the_slot_of_a_try() {
        let _env = direct::MBB_ENV.lock().await;
        for dialled in [true, false] {
            let mut t = Two::on_derp([true; 2]).await;
            t.ends[0].is_ready(None).await;
            t.talk(5).await;
            let packet = test_genuine_init(&t.ends[1].keys.secret, t.ends[1].pk);
            let e = &mut t.ends[0];
            assert!(e.probes[&e.nid].beside.is_some(), "the try has it");
            if dialled {
                e.walk_on_a_lan().await;
            } else {
                let inb = crate::overlay::wg::DirectInbound {
                    src: "192.168.50.9:41000".parse().unwrap(),
                    sock: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                    packet,
                };
                e.rt.handle_direct_inbound(
                    &mut e.wg,
                    &mut e.by_node,
                    &mut e.relay,
                    &e.tun,
                    &e.peers,
                    &mut e.probes,
                    &mut e.bq,
                    inb,
                )
                .await;
            }
            assert_eq!(e.probes[&e.nid].tier, DirectTier::Lan, "at once");
            assert!(e.wg.probe_carrier_is_direct(&e.pk));
            assert!(!e.tries(), "the try is over, and says so");
            assert_eq!(e.on(), Some(RelayKind::Derp));
            t.carries().await;
        }
    }

    /// While a direct probe is out, a link that is ready waits for its verdict.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_try_waits_for_a_direct_probe() {
        let _env = direct::MBB_ENV.lock().await;
        let mut t = Two::on_derp([true; 2]).await;
        t.ends[0].walk_on_a_lan().await;
        for e in &mut t.ends {
            e.is_ready(None).await;
        }
        let ready = Instant::now();
        let once = |_: &Two| ready.elapsed() > SLOT_AGAIN * 6 / 5;
        t.until("it asked for the slot again", once).await;
        let e = &mut t.ends[0];
        assert_eq!(e.probes[&e.nid].tier, DirectTier::Lan, "it keeps the slot");
        assert_eq!(e.on(), Some(RelayKind::Derp));
        e.probes.get_mut(&e.nid).unwrap().since -= LAN_HANDSHAKE_DEADLINE;
        e.sweep_probes(SweepCause::Tick).await;
        assert!(e.probes.is_empty(), "it failed");
        t.both_go_over().await;
        t.carries_without_derp().await;
    }

    /// The server's pin ends a try and its build, so who dials the address later meets
    /// nobody. The build used to go on and let such a device in, which was the fault itself:
    /// this end threw the result away, and the device was on a carrier that nobody had here.
    /// Who met it before moves nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pin_ends_a_try() {
        for met in [false, true] {
            let mut t = Two::on_derp([true; 2]).await;
            t.ends[0].is_ready(Some(true)).await;
            let mut stranger = None;
            if met {
                stranger = Some(a_stranger_meets(&mut t).await);
            }
            let e = &mut t.ends[0];
            e.rt.end_try_for_pin(
                &e.nid,
                &mut e.wg,
                &mut e.by_node,
                e.relay.as_mut().unwrap(),
                &mut e.probes,
                &mut e.bq,
            )
            .await;
            assert!(!e.tries() && e.probes.is_empty());
            assert!(e.bq.tasks.is_empty(), "its build goes on");
            if !met {
                let (at, wait) = (e.leg.local_addr().unwrap(), Duration::from_secs(2));
                let dial = Carrier::quic_relay(leg().await, at, false, 1280 + WG_OVERHEAD, wait);
                assert!(dial.await.is_err(), "somebody serves there");
            }
            assert!(t.ends[0].probes.is_empty(), "too late");
            t.carries().await;
            assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2]);
            drop(stranger);
        }
    }

    /// `/derp` dies under a try, met or not. The pair starts anew at once: its floor is
    /// back in the same sweep, a relay is asked for, and nothing of the try is left to
    /// keep the next walk from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_try_ends_with_the_derp_link_it_stands_beside() {
        for met in [false, true] {
            let mut t = Two::on_derp([true; 2]).await;
            t.ends[0].is_ready(Some(true)).await;
            if met {
                a_stranger_meets(&mut t).await;
            }
            let e = &mut t.ends[0];
            e.said();
            let born = e.since();
            e.wg.test_carrier(&e.pk).mark_dead();
            e.health().await;
            e.look().await;
            assert!(!e.tries() && e.probes.is_empty(), "{met}");
            assert!(e.on() == Some(RelayKind::Derp) && e.since() > born);
            assert_eq!(e.said(), (1, 0), "a new one is asked for");
        }
    }

    /// The direct sockets are bound anew: a try has one of its own, and goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_try_outlives_the_direct_sockets() {
        let mut t = Two::on_derp([true; 2]).await;
        t.ends[0].is_ready(None).await;
        t.talk(5).await;
        let e = &mut t.ends[0];
        let (tx, _rx) = mpsc::channel(4);
        let mut alloc_q = RelayAllocQueue::new(tx);
        e.rt.teardown_direct_carriers(
            &mut e.wg,
            &mut e.by_node,
            &mut e.probes,
            &mut e.relay,
            &mut e.bq,
            &mut alloc_q,
            &e.tun,
            &[],
        )
        .await;
        assert!(e.probes.values().any(|p| p.beside.is_some()));
        t.ends[1].is_ready(None).await;
        t.both_go_over().await;
        t.carries_without_derp().await;
    }

    /// `ROOMLERD_OVERLAY_RELAY_MBB=0`: the link takes `/derp`'s place the moment it is
    /// ready, the peer's next `/derp` frame brings this end back, a build that met nobody
    /// says nothing and keeps its slot, and the address stays advertised. All of it as
    /// before #5312.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_the_switch_off_it_is_as_it_was() {
        let mut t = Two::on_derp([false; 2]).await;
        t.ends[0].rt.relay_try.window = SHORT;
        t.ends[0].is_ready(Some(true)).await;
        assert_eq!(t.ends[0].on(), Some(RelayKind::Turn), "at once");
        assert!(!t.ends[0].by_node[&t.ends[0].nid].fresh_from_derp());
        let ready = Instant::now();
        let back = |t: &Two| t.settled() && ready.elapsed() > SHORT * 2;
        t.until("it is brought back", back).await;
        let e = &t.ends[0];
        let there_and_back = [
            Some(RelayKind::Derp),
            Some(RelayKind::Turn),
            Some(RelayKind::Derp),
        ];
        assert_eq!(e.was_on, there_and_back);
        assert!(e.bq.in_flight.contains_key(&e.nid) && e.advertises());
        assert!(e.probes.is_empty() && e.by_node[&e.nid].trying.is_none());
    }

    /// The pair's better tier is a relay again: both ends make that link beside `/derp`,
    /// whichever is first, and move on the handshake.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrade_is_made_beside_derp() {
        let rows = [(0, true), (1, false)];
        all_at_once(rows.map(|(first, quic)| move || both_regrade(first, quic))).await;
    }

    async fn both_regrade(first: usize, quic: bool) {
        let mut t = Two::after_a_pin([true; 2]).await;
        for i in [first, 1 - first] {
            let e = &mut t.ends[i];
            let born = e.since();
            e.walk(None).await;
            assert!(e.regrades() && e.said().0 == 1, "it asks for a relay");
            e.walk(None).await;
            assert_eq!(e.said().0, 0, "once");
            assert_eq!(e.since(), born, "and `/derp` is not touched");
            t.talk_without_a_gap(5).await;
            t.ends[i].is_ready(quic.then_some(i == first)).await;
            t.talk_without_a_gap(5).await;
        }
        t.both_go_over().await;
        t.carries_without_derp().await;
        assert!(t.ends.iter().all(|e| !e.regrades()), "it held");
    }

    /// The end that dials the anchor's address has none of its own and asks the server for
    /// nothing. It dials when it looks and the address is out: at the regrade's first look,
    /// or at a later one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrades_dialler_dials_the_anchors_address() {
        all_at_once([true, false].map(|out| move || the_dialler_regrades(out))).await;
    }

    async fn the_dialler_regrades(out: bool) {
        let mut t = Two::after_a_pin([true; 2]).await;
        let at = [0, 1].map(|i| t.ends[i].leg.local_addr().unwrap().to_string());
        for (e, theirs) in t.ends.iter_mut().zip([&at[1], &at[0]]) {
            let np = e.peers.get_mut(&e.nid).unwrap();
            np.supports_relay_single = true;
            np.srflx_endpoints = vec![theirs.clone()];
            np.endpoints.clear();
            let leg: Arc<dyn RelayConn> = e.leg.clone();
            e.relay.as_mut().unwrap().dials_from = Some(leg);
        }
        let [anchor, dials] = &mut t.ends;
        if !out {
            dials.walk(None).await;
            assert!(
                dials.regrades() && !dials.tries(),
                "it waits for an address"
            );
        }
        anchor.walk(None).await;
        anchor.is_ready(Some(true)).await;
        dials.peers.get_mut(&dials.nid).unwrap().endpoints = vec![at[0].clone()];
        dials.walk(None).await;
        assert!(dials.bq.in_flight.contains_key(&dials.nid), "it dials");
        assert_eq!(dials.said(), (0, 0), "with nothing of the server's");
        t.both_go_over().await;
        t.carries_without_derp().await;
        assert!(t.ends.iter().all(|e| !e.regrades()), "it held");
    }

    /// Only this end regrades. The pair loses nothing by it: `/derp` carries on, on its old
    /// session. The next one needs a reason, or two hours.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrade_that_nobody_meets_costs_the_pair_nothing() {
        all_at_once([true, false].map(|ready| move || nobody_meets_it(ready))).await;
    }

    async fn nobody_meets_it(ready: bool) {
        let mut t = Two::after_a_pin([true; 2]).await;
        let e = &mut t.ends[0];
        let born = e.since();
        e.rt.relay_try.window = SHORT;
        e.walk(None).await;
        if ready {
            e.is_ready(Some(true)).await;
            let gaps = t.until("the try ends", |t| !t.ends[0].tries()).await;
            assert!(gaps.iter().all(|g| *g < GAP), "a gap: {gaps:?}");
        } else {
            // The server never grants it.
            e.regrade_look(Duration::from_secs(121)).await;
        }
        let e = &mut t.ends[0];
        assert!(e.on() == Some(RelayKind::Derp) && e.since() == born);
        assert!(!e.regrades() && !e.tries(), "{ready}");
        assert!(!e.is_due(700) && !e.is_due(6_000), "a strike: {ready}");
        assert!(e.is_due(7_300));
        t.carries().await;
    }

    /// Both ends' regrades ended, and each tells the server that its address is gone, once.
    /// The other end walks for that list, and nothing begins again.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_list_of_a_try_that_ended_starts_nothing_at_the_other_end() {
        let mut t = Two::after_a_pin([true; 2]).await;
        for e in &mut t.ends {
            e.rt.relay_try.window = SHORT;
            e.walk(None).await;
            e.is_ready(Some(true)).await;
            assert_eq!(e.said(), (1, 1));
        }
        let over = |t: &Two| t.ends.iter().all(|e| !e.tries());
        t.until("both tries end", over).await;
        for e in &mut t.ends {
            for _ in 0..3 {
                e.relay.as_mut().unwrap().send_owed_list().await;
            }
            assert_eq!(e.said(), (0, 1));
        }
        for e in &mut t.ends {
            let np = e.peers.get_mut(&e.nid).unwrap();
            assert_eq!(np.endpoints.len(), 1, "the one that is gone");
            np.endpoints.clear();
            for _ in 0..3 {
                e.walk(None).await;
                e.look().await;
            }
            assert_eq!(e.said(), (0, 0));
            assert!(!e.regrades() && !e.tries() && !e.is_due(700));
        }
        assert_eq!(t.both_on(), [Some(RelayKind::Derp); 2]);
    }

    /// The relay cannot be had. The walk asks again while the regrade has its time, as it
    /// does for a peer without a carrier, and then it is over with a strike.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrade_whose_relay_fails_asks_again() {
        let mut t = Two::after_a_pin([true; 2]).await;
        let e = &mut t.ends[0];
        let born = e.since();
        for _ in 0..2 {
            e.walk(None).await;
            assert!(e.regrades() && e.said().0 == 1, "it asks");
            e.relay.as_mut().unwrap().relay_failed(&e.nid);
        }
        e.regrade_look(Duration::from_secs(121)).await;
        assert!(!e.regrades() && !e.tries() && e.since() == born);
        assert!(!e.is_due(700) && e.is_due(7_300), "one strike");
        t.carries().await;
    }

    /// `/derp` is the best tier again before the link is there: the regrade is called off,
    /// and that is no strike.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrade_is_called_off_when_derp_is_best_again() {
        let mut t = Two::after_a_pin([true; 2]).await;
        let e = &mut t.ends[0];
        let born = e.since();
        e.walk(None).await;
        assert!(e.regrades());
        e.relay.as_mut().unwrap().set_udp_relay_ok(false);
        e.walk(None).await;
        assert!(!e.regrades() && !e.tries() && e.since() == born);
        e.relay.as_mut().unwrap().set_udp_relay_ok(true);
        assert!(e.is_due(700), "no strike");
        t.carries().await;
    }

    /// A pin that comes while a regrade waits for its link ends it, and nothing of it is
    /// left that could bring a relay link later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pin_ends_a_regrade() {
        let mut t = Two::after_a_pin([true; 2]).await;
        let e = &mut t.ends[0];
        let born = e.since();
        e.walk(None).await;
        let r = e.relay.as_mut().unwrap();
        let (probes, bq) = (&mut e.probes, &mut e.bq);
        e.rt.end_try_for_pin(&e.nid, &mut e.wg, &mut e.by_node, r, probes, bq)
            .await;
        let again = r.force_derp(e.nid, Duration::from_secs(1_800), None);
        assert!(again.is_none(), "a slot of the regrade's is left");
        assert!(!e.regrades() && !e.tries() && e.since() == born);
        t.carries().await;
    }

    /// The direct path comes first here too: it is dialled while a regrade waits for its
    /// link, and the link then waits for the verdict.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrade_leaves_the_slot_to_a_direct_probe() {
        let _env = direct::MBB_ENV.lock().await;
        let mut t = Two::after_a_pin([true; 2]).await;
        let e = &mut t.ends[0];
        e.walk(None).await;
        e.walk_on_a_lan().await;
        assert!(e.regrades() && e.on() == Some(RelayKind::Derp));
        assert_eq!(e.probes[&e.nid].tier, DirectTier::Lan);
        e.is_ready(None).await;
        t.talk_without_a_gap(10).await;
        let e = &t.ends[0];
        assert_eq!(e.probes[&e.nid].tier, DirectTier::Lan, "it waits");
    }

    /// The walk does not look at a regrade while a direct probe is out, and that is not the
    /// regrade's time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrades_time_begins_again_after_a_direct_probe() {
        let _env = direct::MBB_ENV.lock().await;
        let mut t = Two::after_a_pin([true; 2]).await;
        let e = &mut t.ends[0];
        e.walk(None).await;
        e.walk_on_a_lan().await;
        e.regrade_look(Duration::from_secs(100)).await;
        e.probes.get_mut(&e.nid).unwrap().since -= LAN_HANDSHAKE_DEADLINE;
        e.sweep_probes(SweepCause::Tick).await;
        assert!(e.probes.is_empty(), "it failed");
        e.regrade_look(Duration::from_secs(219)).await;
        assert!(e.regrades(), "119 s after the probe");
        e.regrade_look(Duration::from_secs(221)).await;
        assert!(!e.regrades() && !e.is_due(700), "and 121 s after it");
    }

    /// Both regrade, and one of them is an older release, which drops `/derp` for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regrade_against_an_older_peer() {
        let rows = [(true, 0), (true, 1), (false, 0), (false, 1)];
        all_at_once(rows.map(|(quic, old)| move || an_older_peer_regrades(quic, old))).await;
    }

    async fn an_older_peer_regrades(quic: bool, old: usize) {
        let what = format!("quic {quic}, old {old}");
        let mut t = Two::after_a_pin([old != 0, old != 1]).await;
        for i in [0, 1] {
            t.ends[i].walk(None).await;
        }
        assert_eq!(t.ends[old].on(), None, "as it was");
        assert_eq!(t.ends[1 - old].on(), Some(RelayKind::Derp));
        for i in [0, 1] {
            t.ends[i].is_ready(quic.then_some(i == 0)).await;
        }
        let gaps = t.agree(&what).await;
        let [a, b] = &t.ends;
        println!("{what}: {gaps:?}, {:?} {:?}", a.was_on, b.was_on);
        assert!(gaps.iter().all(|g| *g < GAP_OLD), "{what}");
    }

    /// #5309 — the address that was dialled is another device's, and nobody answers there. The
    /// link is given up, and the next walk dials the peer's other address: it does not wait
    /// for the first dial to end, which goes on for 90 s. An older peer does not say whose
    /// address is whose, so this is how its dialler finds the right one.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_next_address_is_dialled_once_the_first_link_is_given_up() {
        let mut t = Two::on_derp([true; 2]).await;
        let e = &mut t.ends[0];
        let (one, other) = (leg().await, leg().await);
        let both = [&one, &other].map(|l| l.local_addr().unwrap());
        let np = e.peers.get_mut(&e.nid).unwrap();
        np.supports_relay_single = true;
        np.endpoints = both.iter().map(|a| a.to_string()).collect();
        np.srflx_endpoints.clear();
        let r = e.relay.as_mut().unwrap();
        r.forget(&e.nid);
        r.set_coturn_ips(vec![RELAY]);
        r.dials_from = Some(leg().await);
        // This end has no `/derp`, so the relay is all it has.
        e.mux.mark_down();
        e.wg.test_carrier(&e.pk).mark_dead();
        e.health().await;
        let mut dialled = Vec::new();
        for _ in 0..2 {
            e.walk(None).await;
            assert_eq!(e.on(), Some(RelayKind::Turn), "after {dialled:?}");
            assert!(e.bq.in_flight.contains_key(&e.nid), "it waits to be met");
            let link = e.by_node.get_mut(&e.nid).unwrap();
            dialled.push(link.carrier_dst.unwrap());
            link.since -= RELAY_HANDSHAKE_DEADLINE;
            e.health().await;
            assert_eq!(e.on(), None, "nobody answered");
        }
        dialled.sort();
        let mut both = both;
        both.sort();
        assert_eq!(dialled, both, "each once");
    }

    /// The switch goes by the name in the docs. This test binary once more, because the
    /// environment is one for all the cells of a process.
    #[test]
    fn the_switch_has_the_name_in_the_docs() {
        const VALUE: &str = "RELAY_MBB_CELL_EXPECTS";
        if let Ok(on) = std::env::var(VALUE) {
            let now = RelayTry::from_env();
            assert_eq!(now.on, on == "on");
            let waits = (now.window, now.derp_mute);
            assert_eq!(waits, (QUIC_UPGRADE_DEADLINE, MUTE_RELAY_AFTER));
            return;
        }
        for (value, on) in [("0", "off"), ("1", "on")] {
            let name = "overlay::runtime::relay_try::tests::the_switch_has_the_name_in_the_docs";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env(VALUE, on)
                .env("ROOMLERD_OVERLAY_RELAY_MBB", value)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
        }
    }

    mod first_echo;
}
