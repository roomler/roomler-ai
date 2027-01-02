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
//!    One lost datagram is no answer to anything, so it is asked again every
//!    [`FOLLOW_ASK_EVERY`] until [`MAJOR_POKE_DEADLINE`].
//! 3. Unanswered for [`FOLLOW_PROBE_AFTER`], a `/derp` carrier is built in the
//!    make-before-break probe slot, and it initiates.
//! 4. [`follow_tick`] decides: stay, moved or gone. The peer's own initiation on
//!    the carrier counts as its answer.
//!
//! The invariants, each of which a change here has to keep:
//!
//! - **Nothing goes out over `/derp` while the carrier may still answer.** The
//!   probe is BUILT late, not only quiet: a registered session answers the
//!   peer's own stray initiation, and a peer on an older release that gets a
//!   `/derp` frame past its promote grace follows it, break-before-make.
//! - **A strike is booked only for a direct carrier the peer really left.** The
//!   relayed-instead holdoff keeps direct off for 3 to 15 minutes. One follow in 30
//!   minutes is spared it: the first, off a carrier that was silent by itself, books
//!   what this end's own give-up books ([`carrier_was_silent`], #5213).
//!   A `stay` books nothing, unless this end's own sweep then gives the carrier up as
//!   one-way: then the frame was news, and the give-up books it ([`stay_was_wrong`]).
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

/// The question goes out again this often while nothing answers. boringtun
/// repeats an initiation only after 5 s, past [`MAJOR_POKE_DEADLINE`], so
/// without this ONE lost datagram would read as a dead carrier. The deadline
/// bounds it: four initiations a follow, and [`DERP_FOLLOW_COOLDOWN`] spaces
/// the follows, whatever the peer sends.
const FOLLOW_ASK_EVERY: Duration = Duration::from_millis(500);

/// When a peer relays to us again this soon after a `stay` on the same carrier,
/// that carrier's answer is not believed a second time: it proved nothing.
///
/// A path can pass handshakes and drop data. A peer that left such a path for
/// `/derp` still answers the question there, on a shadow probe (#33: an init is
/// always answered from a relay). Then either it stays on `/derp` and this end
/// does not, or its probe latches and takes it BACK, until its health check
/// gives the path up once more. Every new frame would ask and read `stay`
/// again. Before FR-139 the first follow ended that. So the second one goes by
/// the peer's own packets, and by the carrier's SILENCE, which still proves
/// that the path is dead.
const FOLLOW_STAY_MEMORY: Duration = Duration::from_secs(60);

/// A carrier that is not believed is asked this late. The question can take a
/// peer back onto the path it left (above), so the `/derp` probe goes first and
/// a peer that is sending is followed on its packet before the question is out.
/// Only a peer with nothing to send leaves the carrier's silence to decide.
const FOLLOW_ASK_LATE: Duration = Duration::from_secs(1);

/// How long a follow waits for the peer's packets on `/derp` when its carrier
/// answered and is not believed. Shorter than boringtun's 5 s retransmit, so
/// this end puts ONE initiation on `/derp`: a peer on an older release that
/// has just restarted gets it inside its promote grace, never past it.
const FOLLOW_PACKETS_WITHIN: Duration = Duration::from_secs(4);

/// A carrier that brought nothing for longer than this when the peer's frame came
/// was silent by itself: one sweep, and the 2 s in which a live path answers.
///
/// What it tells apart depends on whose packets are lost. Only THIS end's: the peer
/// still sent in the sweep in which it gave up (`carrier_tick`), so this end heard it
/// within that time, and the carrier was not silent. Only the PEER's: this end hears
/// nothing, as on a path that is dead both ways, and cannot tell the two apart. So
/// silence is cheap once in 30 minutes, and not each time
/// ([`on_silent_follow`](path::PathMonitor::on_silent_follow)).
const CARRIER_SILENT_AFTER: Duration =
    Duration::from_secs(FALLBACK_TICK.as_secs() + MAJOR_POKE_DEADLINE.as_secs());

/// #5213 — was the direct carrier `e` silent by itself when the peer's `/derp`
/// frame came, at `at`? Then the frame is no news of the path: this end's own check
/// was about to find the same, or would have if this end had been sending.
///
/// - It never finished a handshake, or
/// - it had brought the peer's packets, and then nothing for
///   [`CARRIER_SILENT_AFTER`] before the frame, and nothing since.
///
/// One that latched and never brought a packet is not silent: a path that passes
/// handshakes and nothing else is what the holdoff is for (#30). One that passes small
/// packets too did bring some. There it is the question that tells: it is answered,
/// and the next follow does not believe that ([`Follow::believed`]).
pub(super) fn carrier_was_silent(wg: &WgDevice, e: &Installed, at: Instant) -> bool {
    if wg.peer_handshake_done(&e.pubkey) != Some(true) {
        return true;
    }
    wg.peer_traffic(&e.pubkey).is_some_and(|(_, rx)| rx > 0)
        && !wg.peer_heard_since_the_sweep(&e.pubkey)
        && at.saturating_duration_since(e.last_rx_at) > CARRIER_SILENT_AFTER
}

/// #3618 — this end's own sweep gives the direct carrier `e` up as one-way. Did a
/// `/derp` frame of the peer's ask about it in the last [`FOLLOW_STAY_MEMORY`], did it
/// answer, by either sign that a `stay` goes by, and has it brought no packet since?
/// Then `Some`: whether it had brought any before.
///
/// Such a path passes handshakes and loses data, and the frame said so first. A
/// give-up books 60 s, which never grows, because each latch clears the strikes: the
/// next dial's handshake passes, the pair goes dark for 20 s, and so on every 80 s. A
/// follow that moves on the frame books the holdoff there (#30, #31), so the give-up
/// does too. A carrier that had brought packets before counts as one that was silent
/// by itself: 60 s once in 30 minutes, for a blip that ended as the question went out
/// (#5213).
///
/// It reads the signs and not the verdict: the sweep can come between the two.
pub(super) fn stay_was_wrong(wg: &WgDevice, e: &Installed, now: Instant) -> Option<bool> {
    let (at, brought) = e.follow_asked?;
    let answered =
        wg.peer_initiator_hs_answered(&e.pubkey, at) || wg.peer_init_answered(&e.pubkey, at);
    let (_, rx) = wg.peer_traffic(&e.pubkey)?;
    (now.saturating_duration_since(at) < FOLLOW_STAY_MEMORY && answered && rx == brought)
        .then_some(rx > 0)
}

/// #3618 — this end's own sweep gives the direct carrier `e` up as one-way. Has it never
/// brought a data packet, not even an empty one, and did it answer the question that the
/// sweep before put to it (`Installed::data_asked`)?
///
/// Then the path passes handshakes and loses data, and that needs no frame of the
/// peer's. One can come inside the promote grace, or not at all: the peer is on the path
/// too, or left `/derp` for another relay. Such a give-up is remembered, for the address
/// it was on ([`book_lost_data`](OverlayRuntime::book_lost_data)). A peer that uses a path
/// that works answers our data on it within about 10 s, whatever its firewall lets out.
/// Ours can start those 10 s anew, so one such give-up is no proof, and costs 60 s.
pub(super) fn only_handshakes_pass(wg: &WgDevice, e: &Installed) -> bool {
    e.data_asked
        .is_some_and(|at| wg.peer_initiator_hs_answered(&e.pubkey, at))
        && !wg.peer_brought_data(&e.pubkey)
}

/// A follow in flight: what [`UpgradeProbe`] needs beyond a probe's own fields.
/// The entry's `since` is when the follow began.
#[derive(Clone)]
pub(super) struct Follow {
    /// [`Installed::since`] of the carrier the question is about.
    incumbent: Instant,
    /// That carrier's tier, for the strike and the log.
    was: DirectTier,
    /// What the `/derp` probe is built from.
    cfg: PeerConfig,
    /// The carrier is asked: a direct one, and (#5312) a relay one that took a `/derp`
    /// link's place a moment ago ([`Installed::fresh_from_derp`]). The peer goes over a
    /// moment later than this end, or went back, and its answer tells the two apart.
    asks: bool,
    /// An answer on the carrier means that the peer stayed. Not on a relay one that is
    /// not asked, and not on one that answered within [`FOLLOW_STAY_MEMORY`].
    believed: bool,
    /// When the carrier was first asked, and last. A relay one mostly never is.
    asked: Option<(Instant, Instant)>,
    /// The `/derp` probe exists.
    built: bool,
}

/// What one look at a follow found.
#[derive(Clone, Copy)]
struct FollowLook {
    /// Since the follow began.
    since: Duration,
    /// The carrier is asked ([`Follow::asks`]). A relay carrier mostly is not: a
    /// relay-to-relay move splits no pair and books no strike, so a latch is
    /// proof enough.
    asks: bool,
    /// An answer means that the peer stayed ([`Follow::believed`]).
    believed: bool,
    /// Since the carrier was first asked, and since it was last.
    asked: Option<(Duration, Duration)>,
    /// The carrier answered the forced rekey.
    answered: bool,
    /// The peer's own initiation came in on the carrier since the follow began,
    /// and was answered. It says as much as an answer: the peer wants this
    /// carrier, and takes it into use when our answer arrives. To leave it then
    /// is to split the pair. A peer that restarted over a slow path says it
    /// before it can answer the question, and before its own packets on `/derp`
    /// ([`Self::payload`]) can be read as a move.
    inited: bool,
    built: bool,
    /// The `/derp` probe's handshake completed: the peer CAN be reached there.
    latched: bool,
    /// An IP packet decrypted on the `/derp` probe: the peer IS there. Only a
    /// peer's active carrier sends payload; two probes that met each other
    /// exchange keepalives. A restarted peer's active carrier is its `/derp`
    /// floor until its direct handshake is through: see [`Self::inited`].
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

/// Is the carrier due the question, for the first time or once more? Pure.
fn ask_now(l: &FollowLook) -> bool {
    l.asks
        && !l.answered
        && match l.asked {
            None => l.believed || l.since >= FOLLOW_ASK_LATE,
            Some((first, last)) => first < MAJOR_POKE_DEADLINE && last >= FOLLOW_ASK_EVERY,
        }
}

/// The verdict, first match wins. Pure.
fn follow_tick(l: &FollowLook) -> FollowVerdict {
    // A latch alone is no proof while a carrier that is asked answers, or has not had
    // its time to: two ends that never moved can latch each other's probes.
    let silent = !l.answered
        && l.asked
            .is_some_and(|(first, _)| first > MAJOR_POKE_DEADLINE);
    let latch_is_proof = !l.asks || silent;
    if l.believed && (l.answered || l.inited) {
        FollowVerdict::Stay
    } else if l.payload || (l.latched && latch_is_proof) {
        FollowVerdict::Moved
    } else if l.since >= STAMP_PROBE_DEADLINE || (l.answered && l.since >= FOLLOW_PACKETS_WITHIN) {
        FollowVerdict::Gone
    } else if !l.built && (!l.believed || l.since >= FOLLOW_PROBE_AFTER) {
        FollowVerdict::Build
    } else {
        FollowVerdict::Wait
    }
}

/// Has the runtime a follow to look at, in flight or owed?
pub(super) fn follows_due(
    upgrade_probes: &HashMap<ObjectId, UpgradeProbe>,
    by_node: &HashMap<ObjectId, Installed>,
) -> bool {
    upgrade_probes.values().any(|p| p.follow.is_some()) || by_node.values().any(|e| e.follow_owed)
}

impl OverlayRuntime {
    /// Book a follow on the direct tier it left, for both ways to follow. Returns
    /// what was booked, for the log line.
    ///
    /// #29, #30: make-before-break would dial the tier again the moment its penalty
    /// lapses, the peer would go on relaying, and the pair would flap. Its frame is
    /// news there, and it holds direct off. #5213: a carrier that was `silent` by
    /// itself is this end's own finding, and costs what its own give-up costs. Once:
    /// the next follow within 30 minutes holds direct off, silent or not.
    pub(super) fn book_follow(
        &self,
        nid: &ObjectId,
        was: DirectTier,
        silent: bool,
    ) -> &'static str {
        let mbb = crate::overlay::direct::make_before_break_enabled();
        let now = Instant::now();
        let mut own = false;
        self.shadow(|s| {
            if silent {
                own = s.mon.on_silent_follow(nid, was, mbb, now);
            } else {
                s.mon.on_peer_relayed_instead(nid, was, mbb, now);
            }
        });
        if own { "own-penalty" } else { "holdoff" }
    }

    /// #3618 — book this end's own give-up of the direct carrier `e` whose path
    /// [`only_handshakes_pass`]: 60 s for the tier, as any give-up costs, and the address is
    /// remembered. From the tier's second one on, the address is held. Returns what was
    /// booked, for the log line.
    pub(super) fn book_lost_data(
        &self,
        nid: &ObjectId,
        e: &Installed,
        now: Instant,
    ) -> &'static str {
        let mbb = crate::overlay::direct::make_before_break_enabled();
        let held = self.shadow(|s| {
            s.mon.on_death(nid, e.tier, DeathReason::OneWay, mbb, now);
            e.carrier_dst
                .is_some_and(|dst| s.mon.on_lost_data(nid, e.tier, dst.ip(), e.initiated, now))
        });
        if held.unwrap_or(false) {
            "address-held"
        } else {
            "address-remembered"
        }
    }

    /// Start a follow for a peer held on an established carrier: ask a direct
    /// carrier whether the peer is still there (and a relay one that took a `/derp`
    /// link's place a moment ago), or go straight to the `/derp` probe for a relay
    /// one. The caller has run the follow's gates. Returns whether a pair moved, as
    /// [`drive_follows`](Self::drive_follows) does: this one cannot have yet, another
    /// one in flight can.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_follow(
        &self,
        nid: ObjectId,
        cfg: PeerConfig,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
    ) -> bool {
        let Some(e) = by_node.get_mut(&nid) else {
            return false;
        };
        // One that waited behind a direct probe came while the carrier was to be asked.
        let asks = e.is_direct || e.fresh_from_derp() || e.follow_owed;
        let believed = asks
            && e.follow_stayed
                .is_none_or(|t| t.elapsed() >= FOLLOW_STAY_MEMORY);
        debug!(
            peer = %nid, was = ?e.tier, believed,
            "overlay relay: a /derp frame from a peer held on another carrier — asking before following (FR-139)"
        );
        let now = Instant::now();
        if believed {
            let brought = wg.peer_traffic(&e.pubkey).map_or(0, |(_, rx)| rx);
            e.follow_asked = Some((now, brought));
        }
        upgrade_probes.insert(
            nid,
            UpgradeProbe {
                pubkey: e.pubkey,
                overlay_ip: e.overlay_ip,
                dst: SocketAddr::from(([0, 0, 0, 0], 0)),
                tier: DirectTier::Relay,
                since: now,
                initiated: true,
                local: None,
                beside: None,
                follow: Some(Follow {
                    incumbent: e.since,
                    was: e.tier,
                    cfg,
                    asks,
                    believed,
                    asked: None,
                    built: false,
                }),
            },
        );
        self.drive_follows(
            wg,
            by_node,
            relay,
            tun,
            current_peers,
            upgrade_probes,
            relay_bq,
        )
        .await
    }

    /// Start the follows that a direct probe held up ([`Installed::follow_owed`]):
    /// it had the slot when the frame came. Settled now, it left the carrier in
    /// place, or it replaced it and the mark went with that carrier.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_owed_follows(
        &self,
        wg: &mut WgDevice,
        by_node: &mut HashMap<ObjectId, Installed>,
        relay: &mut Option<RelayCoordinator>,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        upgrade_probes: &mut HashMap<ObjectId, UpgradeProbe>,
        relay_bq: &mut RelayBuildQueue,
        cooldown: &mut HashMap<ObjectId, Instant>,
    ) -> bool {
        let owed: Vec<(ObjectId, [u8; 32])> = by_node
            .iter()
            .filter(|(nid, e)| e.follow_owed && !upgrade_probes.contains_key(nid))
            .map(|(nid, e)| (*nid, e.pubkey))
            .collect();
        let mut moved = false;
        for (nid, pk) in owed {
            moved |= self
                .demote_follow(
                    pk,
                    wg,
                    by_node,
                    relay,
                    tun,
                    current_peers,
                    upgrade_probes,
                    relay_bq,
                    cooldown,
                )
                .await;
            if let Some(e) = by_node.get_mut(&nid) {
                e.follow_owed = false;
            }
        }
        moved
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
        current_peers: &HashMap<ObjectId, NetmapPeer>,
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
            let (asks, direct, silent) = match by_node.get(&nid) {
                // One that answered within [`FOLLOW_STAY_MEMORY`] was not silent.
                Some(e) if e.since == f.incumbent => (
                    f.asks,
                    e.is_direct,
                    f.believed && carrier_was_silent(wg, e, p.since),
                ),
                None => (false, false, false),
                Some(_) => {
                    debug!(peer = %nid, "overlay relay: follow ended — the carrier it asked about was replaced");
                    if f.built {
                        wg.drop_direct_probe(&pk).await;
                    }
                    upgrade_probes.remove(&nid);
                    continue;
                }
            };
            let ago = |t: Instant| now.saturating_duration_since(t);
            let look = FollowLook {
                since: ago(p.since),
                asks,
                believed: asks && f.believed,
                asked: f.asked.map(|(first, last)| (ago(first), ago(last))),
                answered: asks
                    && f.asked
                        .is_some_and(|(first, _)| wg.peer_initiator_hs_answered(&pk, first)),
                inited: asks && wg.peer_init_answered(&pk, p.since),
                built: f.built,
                latched: f.built && wg.probe_handshake_done(&pk) == Some(true),
                payload: f.built && wg.probe_saw_payload(&pk),
            };
            let was = f.was;
            // From the first question to each answer, by the receive path's
            // stamps.
            let poke_ms = look
                .asked
                .filter(|_| look.answered)
                .zip(wg.peer_initiator_hs_age(&pk))
                .map(|((first, _), age)| first.saturating_sub(age).as_millis() as u64);
            let verdict = follow_tick(&look);
            let settled = !matches!(verdict, FollowVerdict::Wait | FollowVerdict::Build);
            if !settled && ask_now(&look) {
                f.asked = Some((f.asked.map_or(now, |(first, _)| first), now));
                wg.poke_handshake(&pk);
            }
            let probe_ms = wg
                .probe_handshake_latency_ms(&pk, p.since)
                .filter(|_| f.built);
            match verdict {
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
                        inited = look.inited,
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
                        let booked = if direct {
                            self.book_follow(&nid, was, silent)
                        } else {
                            "nothing"
                        };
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
                        self.keep_subnets(wg, tun, nid, pk, current_peers).await;
                        moved = true;
                        crate::evidence::FOLLOW_MOVED.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            peer = %nid, ?was, verdict = "moved", poke_ms, probe_ms,
                            payload = look.payload, booked,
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
    use crate::overlay::router::Cidr;
    use crate::overlay::wg::test_genuine_init;
    use crate::transport::derp::OutboundFrame;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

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
        /// What A put on `/derp` of its own accord: its answers are not in it.
        a_derp_own: Arc<AtomicUsize>,
        /// The path between the two LAN sockets, when a cell wants to meddle.
        hop: Option<Hop>,
        /// What reached B's TUN.
        b_got: mpsc::Receiver<Vec<u8>>,
        a_got: mpsc::Receiver<Vec<u8>>,
        /// The address of A's that B takes its dials to go to. `None`: where they go.
        at: Option<SocketAddr>,
        /// B's carriers come from dials of A's.
        theirs: bool,
        /// The control socket: a relay request needs one to be sent on.
        _to_server: mpsc::Receiver<ClientMsg>,
        far: Far,
    }

    /// A's own runtime, for the cells in which A gives the carrier up by itself.
    struct Far {
        rt: OverlayRuntime,
        relay: Option<RelayCoordinator>,
        /// B's node id, as A knows it.
        nid: ObjectId,
        peers: HashMap<ObjectId, NetmapPeer>,
        by_node: HashMap<ObjectId, Installed>,
        _to_server: mpsc::Receiver<ClientMsg>,
    }

    impl Far {
        fn new(kp_a: &WgKeypair, kp_b: &WgKeypair, mux_a: &Arc<DerpMux>) -> Self {
            let (tx, to_server) = mpsc::channel::<ClientMsg>(64);
            let (tun, _inj, _del) = MockTun::new();
            let tf: TunFactory = Box::new(move |_, _, _| Ok(tun.clone() as Arc<dyn TunIo>));
            let pk_a = kp_a.public.to_bytes();
            let nid = ObjectId::from_bytes([13, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
            Self {
                rt: OverlayRuntime::new_relay(kp_a.clone(), tx.clone(), tf, 1280),
                relay: Some(RelayCoordinator::new(
                    tx,
                    pk_a,
                    true,
                    vec![],
                    Some(mux_a.clone()),
                )),
                nid,
                peers: HashMap::from([(nid, test_netmap_peer(nid, IP_B, kp_b))]),
                by_node: HashMap::new(),
                _to_server: to_server,
            }
        }
    }

    /// Whose packets the path loses. Both ends send, but in the last row B only
    /// answers.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Loss {
        /// Nothing arrives, either way.
        Both,
        /// B's packets are lost and A's arrive.
        FromB,
        /// A's packets are lost and B's would arrive. But B has nothing to answer,
        /// so A hears nothing either.
        FromA,
    }

    /// Whose data a path loses that passes every handshake, as a filter in the field
    /// does. B is the end that dials it.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Filter {
        Both,
        FromB,
        FromA,
    }

    /// The release A runs: how its give-up shows on `/derp`.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Release {
        /// On its floor in the same sweep (#5213).
        This,
        /// Bare until its next walk, which comes this many seconds later.
        Older(u64),
    }

    /// One way over `/derp`: much slower than the loopback LAN, as in the field.
    const DERP_ONE_WAY: Duration = Duration::from_millis(40);

    /// `from`'s outbound frames `[dst || payload]` arrive at `to` as
    /// `[src || payload]`.
    fn bridge(
        mut out: mpsc::Receiver<OutboundFrame>,
        from: [u8; 32],
        to: Arc<DerpMux>,
        sent: Option<Arc<AtomicUsize>>,
    ) {
        tokio::spawn(async move {
            while let Some((_, frame)) = out.recv().await {
                if let Some(n) = &sent {
                    n.fetch_add(1, Ordering::Relaxed);
                }
                let to = to.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(DERP_ONE_WAY).await;
                    to.deliver(&[&from[..], &frame[32..]].concat());
                });
            }
        });
    }

    /// Counts what goes out to say something: a question (type 1) or data (type 4). An
    /// answer (type 2) only says that the other end asked.
    fn count_own(
        mut out: mpsc::Receiver<OutboundFrame>,
        own: Arc<AtomicUsize>,
    ) -> mpsc::Receiver<OutboundFrame> {
        let (tx, counted) = mpsc::channel(64);
        tokio::spawn(async move {
            while let Some(frame) = out.recv().await {
                if let Some(1 | 4) = frame.1.get(32) {
                    own.fetch_add(1, Ordering::Relaxed);
                }
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        counted
    }

    /// A UDP hop between B and A. It counts B's handshake initiations, and
    /// drops the next `lose` of them.
    struct Hop {
        addr: SocketAddr,
        lose: Arc<AtomicUsize>,
        inits: Arc<AtomicUsize>,
        /// What a datagram takes from one end to the other, in ms.
        one_way: Arc<AtomicU64>,
        /// What A sends arrives, and nothing that B sends does.
        deaf: Arc<AtomicBool>,
        /// What B sends arrives, and nothing that A sends does.
        mute: Arc<AtomicBool>,
        /// Nothing arrives, either way.
        down: Arc<AtomicBool>,
        /// WireGuard's data is lost, packets and keepalives, and handshakes pass: what
        /// A sends, and what B sends.
        no_data: [Arc<AtomicBool>; 2],
        /// A datagram longer than this is lost, either way. 0: none is.
        narrow: Arc<AtomicUsize>,
    }

    /// What ends a direct carrier on which nothing comes back.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Ends {
        /// The pair has no more than its pings. B's sweep finds the silence after 30 s, asks, and
        /// nobody has answered 15 s later.
        Asked,
        /// The same on the public tier, where the answer has more time and the silence is over
        /// its 60 s first.
        Stale,
        /// B sends in every sweep, and the third one in a row brings nothing.
        InUse,
        /// B's network changed, and the question of that went unanswered for 2 s.
        Major,
    }

    async fn hop(a: SocketAddr) -> Hop {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let h = Hop {
            addr: sock.local_addr().unwrap(),
            lose: Arc::default(),
            inits: Arc::default(),
            one_way: Arc::default(),
            deaf: Arc::default(),
            mute: Arc::default(),
            down: Arc::default(),
            no_data: Default::default(),
            narrow: Arc::default(),
        };
        let (lose, inits) = (h.lose.clone(), h.inits.clone());
        let (one_way, deaf) = (h.one_way.clone(), h.deaf.clone());
        let (mute, down) = (h.mute.clone(), h.down.clone());
        let (no_data, narrow) = (h.no_data.clone(), h.narrow.clone());
        tokio::spawn(async move {
            let (mut buf, mut b) = ([0u8; 2048], None);
            let pass = |d: &[u8], to: SocketAddr| {
                let (sock, d) = (sock.clone(), d.to_vec());
                let late = Duration::from_millis(one_way.load(Ordering::Relaxed));
                tokio::spawn(async move {
                    tokio::time::sleep(late).await;
                    sock.send_to(&d, to).await.ok();
                });
            };
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                    continue;
                };
                let longest = narrow.load(Ordering::Relaxed);
                if down.load(Ordering::Relaxed) || (longest > 0 && n > longest) {
                    continue;
                }
                if buf[0] == 4 && no_data[usize::from(from != a)].load(Ordering::Relaxed) {
                    continue;
                }
                if from == a {
                    if let Some(b) = b.filter(|_| !mute.load(Ordering::Relaxed)) {
                        pass(&buf[..n], b);
                    }
                    continue;
                }
                b = Some(from);
                if buf[0] == 1 {
                    inits.fetch_add(1, Ordering::Relaxed);
                    let left = lose.load(Ordering::Relaxed);
                    if left > 0 {
                        lose.store(left - 1, Ordering::Relaxed);
                        continue;
                    }
                }
                if !deaf.load(Ordering::Relaxed) {
                    pass(&buf[..n], a);
                }
            }
        });
        h
    }

    impl Pair {
        async fn new() -> Self {
            let (kp_a, kp_b) = (WgKeypair::generate(), WgKeypair::generate());
            let (pk_a, pk_b) = (kp_a.public.to_bytes(), kp_b.public.to_bytes());
            let (mux_a, out_a) = DerpMux::new(pk_a);
            let (mux_b, out_b) = DerpMux::new(pk_b);
            let derp_sent = Arc::new(AtomicUsize::new(0));
            let a_derp_own = Arc::new(AtomicUsize::new(0));
            let out_a = count_own(out_a, a_derp_own.clone());
            bridge(out_a, pk_a, mux_b.clone(), None);
            bridge(out_b, pk_b, mux_a.clone(), Some(derp_sent.clone()));
            let (tx, to_server) = mpsc::channel::<ClientMsg>(16);
            let (tun_mock, _inj, _del) = MockTun::new();
            let tf: TunFactory = {
                let m = tun_mock.clone();
                Box::new(move |_, _, _| Ok(m.clone() as Arc<dyn TunIo>))
            };
            let mut rt = OverlayRuntime::new_relay(kp_b.clone(), tx.clone(), tf, 1280);
            rt.follow_mbb = true;
            let relay = RelayCoordinator::new(tx, pk_b, true, vec![], Some(mux_b.clone()));
            let far = Far::new(&kp_a, &kp_b, &mux_a);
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
                a_derp_own,
                hop: None,
                b_got,
                a_got,
                at: None,
                theirs: false,
                _to_server: to_server,
                far,
            }
        }

        /// B holds A on an established LAN carrier older than the promote
        /// grace. `live`: A answers on it; otherwise its frames go nowhere.
        async fn b_holds_a_on_lan(&mut self, live: bool) {
            let via = self.hop.as_ref().map(|h| h.addr);
            let dst = if live {
                via.unwrap_or(self.sock_a.local_addr().unwrap())
            } else {
                "127.0.0.1:9".parse().unwrap()
            };
            if live {
                let back = via.unwrap_or(self.sock_b.local_addr().unwrap());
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
                // The stamps count whole milliseconds: this handshake must not read
                // as the answer to a question that is asked in the same one.
                tokio::time::sleep(Duration::from_millis(2)).await;
            } else {
                self.b.test_latch_handshake_done(&self.pk_a);
            }
            assert_eq!(self.b.peer_handshake_done(&self.pk_a), Some(true));
            self.by_node.insert(
                self.nid,
                Installed {
                    carrier_dst: Some(self.at.unwrap_or(dst)),
                    ..Installed::base(self.pk_a, IP_A, DirectTier::Lan, old())
                },
            );
        }

        /// B holds A on an established TURN carrier that reaches nobody.
        fn b_holds_a_on_turn(&mut self) {
            self.b_holds_a_on_relay(&DerpMux::new([7; 32]).0);
        }

        /// The same, with the relay in the test's hands.
        fn b_holds_a_on_relay(&mut self, mux: &Arc<DerpMux>) {
            let conn = mux.conn_for(self.pk_a);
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

        /// B holds A on a relay that went in `secs` ago and never shook hands.
        async fn b_holds_a_on_a_mute_relay(&mut self, secs: u64) {
            self.b.remove_peer(&self.pk_a).await;
            let conn = DerpMux::new([7; 32]).0.conn_for(self.pk_a);
            let dst = conn.synth_peer();
            self.b
                .add_peer(self.pk_a, IP_A, Carrier::relay(Arc::new(conn), dst), false);
            let since = Instant::now() - Duration::from_secs(secs);
            self.by_node.insert(
                self.nid,
                Installed::base(self.pk_a, IP_A, DirectTier::Relay, since),
            );
        }

        /// A really is on `/derp`: that is its active carrier for B.
        fn a_is_on_derp(&mut self) {
            let conn = self.mux_a.conn_for(self.pk_b);
            let dst = conn.synth_peer();
            self.a
                .add_peer(self.pk_b, IP_B, Carrier::relay(Arc::new(conn), dst), false);
        }

        /// A never left the LAN, and holds a `/derp` probe for B: its own
        /// follow is asking too.
        async fn a_probes_on_derp(&mut self) {
            let conn = self.mux_a.conn_for(self.pk_b);
            let dst = conn.synth_peer();
            let carrier = Carrier::relay(Arc::new(conn), dst);
            self.a
                .start_relay_probe(self.pk_b, IP_B, carrier, Duration::ZERO)
                .await;
        }

        /// A holds B on a relay and B's question reaches it on the LAN: it is
        /// answered on a shadow probe, as `handle_direct_inbound` does.
        async fn a_answers_the_lan_on_a_probe(&mut self) {
            let back = self.sock_b.local_addr().unwrap();
            self.a
                .start_direct_probe(self.sock_a.clone(), self.pk_b, IP_B, back, false)
                .await;
        }

        /// A's daemon comes back: on its `/derp` floor, with a direct probe out
        /// to B, which is what a restarted runtime does.
        async fn a_restarts(&mut self) {
            self.a_is_on_derp();
            let b = self.hop.as_ref().expect("a path to meddle with").addr;
            self.a
                .start_direct_probe(self.sock_a.clone(), self.pk_b, IP_B, b, true)
                .await;
        }

        /// The signal: an unrouted `/derp` frame from A.
        async fn stray_frame(&mut self) -> bool {
            self.stray_frame_from(self.pk_a).await
        }

        async fn stray_frame_from(&mut self, pk: [u8; 32]) -> bool {
            self.rt
                .demote_follow(
                    pk,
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

        /// The runtime's own arm: what is owed, then what is in flight.
        async fn look(&mut self) -> bool {
            let owed = self
                .rt
                .start_owed_follows(
                    &mut self.b,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    &mut self.cooldown,
                )
                .await;
            let moved = self
                .rt
                .drive_follows(
                    &mut self.b,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                )
                .await;
            owed || moved
        }

        /// Look until the follow settles; how long it took, and whether the
        /// pair moved. `a_talks`: A sends B a packet before every look. A
        /// promotes its own direct probe at its latch, as its runtime does.
        async fn settle(&mut self, a_talks: bool) -> (Duration, bool) {
            let t0 = Instant::now();
            let mut moved = false;
            while !self.probes.is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(10), "never settled");
                if self.a.probe_carrier_is_direct(&self.pk_b)
                    && self.a.probe_handshake_done(&self.pk_b) == Some(true)
                {
                    self.a.promote_direct_probe(&self.pk_b);
                }
                if a_talks {
                    let pkt = synthetic_ipv4(IP_A, IP_B, b"over");
                    self.a.send_ip_packet(&pkt).await;
                }
                moved |= self.look().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            (t0.elapsed(), moved)
        }

        /// The signal, then `settle`. A follow that asks nothing moves the pair
        /// on the frame itself, and reads as `moved` after no time.
        async fn follow(&mut self, a_talks: bool) -> (Duration, bool) {
            let at_once = self.stray_frame().await;
            let (took, moved) = self.settle(a_talks).await;
            (took, at_once || moved)
        }

        /// The follow in flight is this much older.
        fn age_follow(&mut self, by: Duration) {
            let p = self.probes.get_mut(&self.nid).expect("a follow in flight");
            p.since -= by;
            let f = p.follow.as_mut().expect("a follow in flight");
            f.asked = f.asked.map(|(first, last)| (first - by, last - by));
        }

        /// A `stay` was read on B's carrier a moment ago.
        fn just_stayed(&mut self) {
            self.by_node.get_mut(&self.nid).unwrap().follow_stayed = Some(Instant::now());
        }

        /// The real health sweep convicts B's carrier: its own question went
        /// unanswered for 13 s.
        async fn the_carrier_dies(&mut self) {
            self.by_node.get_mut(&self.nid).unwrap().poke = Some(PokeArm {
                at: Instant::now() - Duration::from_secs(13),
                from_major: false,
            });
            assert!(!self.sweep().await, "convicted");
        }

        /// The real health sweep; whether B's carrier is still installed. That
        /// one: a `/derp` floor in its place is another.
        async fn sweep(&mut self) -> bool {
            self.sweep_after(ForcedPoke::No).await
        }

        /// The same, for what the network just did.
        async fn sweep_after(&mut self, force: ForcedPoke) -> bool {
            let since = self.by_node.get(&self.nid).map(|e| e.since);
            self.rt
                .sweep_carrier_health(
                    &mut self.b,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &mut HashMap::new(),
                    &mut test_relay_bq(),
                    &self.peers,
                    force,
                )
                .await;
            since.is_some() && self.by_node.get(&self.nid).map(|e| e.since) == since
        }

        /// #5173 — B's last proof that its packets arrive is 121 s old, so the
        /// sweep asks. It arms its question on a carrier it hears A on.
        async fn the_sweep_asks(&mut self) {
            self.b.test_forget_initiator_hs(&self.pk_a);
            let e = self.by_node.get_mut(&self.nid).unwrap();
            e.since = Instant::now() - POKE_PROOF_AFTER - Duration::from_secs(1);
            e.last_rx_at = Instant::now();
            assert!(e.poke.is_none() && self.sweep().await);
            assert!(self.by_node[&self.nid].poke.is_some(), "no question");
        }

        /// #5173 — A sends for `ms`, B's open question gets `older_s` older, and
        /// the sweep looks at it. Whether the carrier is still installed.
        async fn a_sends_then_sweep(&mut self, ms: u64, older_s: u64) -> bool {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(ms) {
                let pkt = synthetic_ipv4(IP_A, IP_B, b"flows");
                self.a.send_ip_packet(&pkt).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let e = self.by_node.get_mut(&self.nid).unwrap();
            if let Some(p) = e.poke.as_mut() {
                p.at -= Duration::from_secs(older_s);
            }
            let kept = self.sweep().await;
            if let Some(e) = self.by_node.get(&self.nid) {
                assert!(e.last_rx_at > t0, "A was not heard");
            }
            kept
        }

        /// A is approved as the router of `cidr`, and B's carrier has it.
        async fn a_routes(&mut self, cidr: &str) -> Cidr {
            self.peers.get_mut(&self.nid).unwrap().routes = vec![cidr.into()];
            let c = Cidr::parse(cidr).unwrap();
            let (nid, pk) = (self.nid, self.pk_a);
            self.rt
                .install_subnets(&mut self.b, &self.tun, nid, pk, &[c])
                .await;
            c
        }

        /// One sweep interval: both ends send, 5 s pass, and both sweeps look.
        /// `b_too`: B's comes before A gives up. `answers`: B sends one packet for
        /// each that it got, and none of its own.
        async fn tick(&mut self, b_too: bool, answers: bool) {
            for _ in 0..3 {
                self.a
                    .send_ip_packet(&synthetic_ipv4(IP_A, IP_B, b"a"))
                    .await;
                if answers {
                    let got = self.b_got.recv();
                    if !matches!(
                        tokio::time::timeout(Duration::from_millis(50), got).await,
                        Ok(Some(_))
                    ) {
                        continue;
                    }
                }
                self.b
                    .send_ip_packet(&synthetic_ipv4(IP_B, IP_A, b"b"))
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            if let Some(e) = self.by_node.get_mut(&self.nid) {
                e.last_rx_at -= FALLBACK_TICK;
            }
            let tun = self.tun.clone();
            self.far
                .rt
                .sweep_carrier_health(
                    &mut self.a,
                    &mut self.far.by_node,
                    &mut self.far.relay,
                    &tun,
                    &mut HashMap::new(),
                    &mut test_relay_bq(),
                    &self.far.peers,
                    ForcedPoke::No,
                )
                .await;
            if b_too {
                self.sweep().await;
            }
        }

        /// Both ends hold each other on `tier` and send. Then `loss`, and A's own
        /// health check gives the carrier up at its third bad sweep. B hears of it
        /// over `/derp` when it has had one bad sweep itself, or, with `b_first`, B
        /// has had its three before and gave the carrier up too. Which second from
        /// now is the first in which B may try `tier` again.
        async fn blip(&mut self, tier: DirectTier, loss: Loss, a: Release, b_first: bool) -> u64 {
            // Nobody reads the two TUNs here, and a full one stops its device.
            while self.b_got.try_recv().is_ok() || self.a_got.try_recv().is_ok() {}
            let hop_of = |p: &Self| {
                let h = p.hop.as_ref().unwrap();
                (h.down.clone(), h.deaf.clone(), h.mute.clone())
            };
            let answers = loss == Loss::FromA;
            if self.hop.is_none() {
                self.hop = Some(hop(self.sock_a.local_addr().unwrap()).await);
            }
            let (down, deaf, mute) = hop_of(self);
            for flag in [&down, &deaf, &mute] {
                flag.store(false, Ordering::Relaxed);
            }
            // As a promoted probe leaves it, on either end.
            for (rt, nid) in [(&self.rt, &self.nid), (&self.far.rt, &self.far.nid)] {
                let latched = path::ProbeOutcome::Latched { latency_ms: None };
                rt.shadow(|s| {
                    s.mon
                        .on_probe_result(nid, tier, latched, true, Instant::now())
                });
            }
            self.relay.as_mut().unwrap().forget(&self.nid);
            self.far.relay.as_mut().unwrap().forget(&self.far.nid);
            self.cooldown.clear();
            self.b_holds_a_on_lan(true).await;
            let b_side = Installed::base(self.pk_a, IP_A, tier, old());
            self.by_node.insert(self.nid, b_side);
            let a_side = Installed::base(self.pk_b, IP_B, tier, old());
            self.far.by_node.insert(self.far.nid, a_side);

            // Data both ways. B's sweep runs later than A's, so what came before the
            // loss is what its first sweep after it hears.
            self.tick(true, answers).await;
            self.a
                .send_ip_packet(&synthetic_ipv4(IP_A, IP_B, b"last"))
                .await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            while self.b_got.try_recv().is_ok() {}
            match loss {
                Loss::Both => down.store(true, Ordering::Relaxed),
                Loss::FromB => deaf.store(true, Ordering::Relaxed),
                Loss::FromA => mute.store(true, Ordering::Relaxed),
            }
            let held = self.by_node[&self.nid].since;
            let floor = match a {
                Release::This => None,
                Release::Older(_) => self.far.relay.take(),
            };
            self.tick(true, answers).await;
            self.tick(true, answers).await;
            assert!(self.far.by_node[&self.far.nid].is_direct, "A: two bad ones");
            self.tick(b_first, answers).await;
            if b_first {
                self.tick(true, answers).await;
                assert!(self.by_node[&self.nid].since != held, "B gave it up too");
                return self.back_in(tier);
            }
            assert_eq!(self.by_node[&self.nid].since, held, "B still holds it");
            let on = self.far.by_node.get(&self.far.nid).map(|e| e.relay_kind);
            match a {
                Release::This => assert_eq!(on, Some(Some(RelayKind::Derp)), "A's floor"),
                Release::Older(s) => {
                    assert!(on.is_none(), "A is bare");
                    self.far.relay = floor;
                    if loss == Loss::FromB {
                        // What A sent last is heard by B's next sweep.
                        assert!(self.sweep().await);
                    }
                    let e = self.by_node.get_mut(&self.nid).unwrap();
                    e.last_rx_at -= Duration::from_secs(s);
                    self.a_is_on_derp();
                }
            }
            let (_, moved) = self.follow(true).await;
            assert!(moved, "{tier:?} {loss:?} {a:?}: B did not follow");
            assert_eq!(self.kind(), Some(RelayKind::Derp));
            self.back_in(tier)
        }

        /// The frame that B's last question answers came this much earlier.
        fn age_the_frame(&mut self, by: Duration) {
            let e = self.by_node.get_mut(&self.nid).unwrap();
            e.follow_asked = e.follow_asked.map(|(at, rx)| (at - by, rx));
        }

        /// What the path loses from now on.
        fn filter(&self, lost: Option<Filter>) {
            let lose = &self.hop.as_ref().unwrap().no_data;
            let from = |f| lost.is_some_and(|l| l == f || l == Filter::Both);
            lose[0].store(from(Filter::FromA), Ordering::Relaxed);
            lose[1].store(from(Filter::FromB), Ordering::Relaxed);
        }

        /// A holds B on `/derp`, and answers B's question on the path on a shadow probe.
        async fn a_relays_and_answers(&mut self) {
            let via = self.hop.as_ref().unwrap().addr;
            self.a_is_on_derp();
            self.a
                .start_direct_probe(self.sock_a.clone(), self.pk_b, IP_B, via, false)
                .await;
        }

        /// Both ends send, and B's sweep looks. Whether its carrier is still installed.
        async fn send_and_sweep(&mut self) -> bool {
            for _ in 0..3 {
                let (a, b) = (
                    synthetic_ipv4(IP_A, IP_B, b"a"),
                    synthetic_ipv4(IP_B, IP_A, b"b"),
                );
                self.a.send_ip_packet(&a).await;
                self.b.send_ip_packet(&b).await;
            }
            tokio::time::sleep(2 * DERP_ONE_WAY).await;
            self.sweep().await
        }

        /// B dials A, which is on `/derp` and answers on a shadow probe, and the runtime's
        /// own sweep takes the path into use on the latch.
        async fn latch(&mut self, tier: DirectTier) {
            self.cooldown.clear();
            self.relay.as_mut().unwrap().forget(&self.nid);
            // Nothing that A sent in the dial before waits still. With that A would ask as
            // soon as B does, and not when it sends, which is what is counted here.
            self.a.remove_peer(&self.pk_b).await;
            self.a_relays_and_answers().await;
            let via = self.hop.as_ref().unwrap().addr;
            self.b
                .start_direct_probe(self.sock_b.clone(), self.pk_a, IP_A, via, true)
                .await;
            let probe = UpgradeProbe {
                pubkey: self.pk_a,
                overlay_ip: IP_A,
                dst: self.at.unwrap_or(via),
                tier,
                since: Instant::now(),
                initiated: !self.theirs,
                local: None,
                follow: None,
                beside: None,
            };
            self.probes.insert(self.nid, probe);
            let t0 = Instant::now();
            while !self.probes.is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(5), "no handshake");
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.rt
                    .sweep_upgrade_probes(
                        &mut self.b,
                        &mut self.by_node,
                        &mut self.relay,
                        &self.tun,
                        &self.peers,
                        &mut self.probes,
                        &mut self.bq,
                        SweepCause::Latch,
                    )
                    .await;
            }
        }

        /// B dials a path that passes the handshake and the keepalive behind it, which takes A
        /// onto it, and from then on nothing at all, either way. Which second from B's give-up is
        /// the first in which it may dial again. `heard_s`: A was heard for so long before that.
        async fn dial_and_go_dark(&mut self, tier: DirectTier, heard_s: u64, ends: Ends) -> u64 {
            if self.hop.is_none() {
                self.hop = Some(hop(self.sock_a.local_addr().unwrap()).await);
            }
            let h = self.hop.as_ref().unwrap();
            let (down, inits) = (h.down.clone(), h.inits.clone());
            down.store(false, Ordering::Relaxed);
            self.filter(None);
            self.latch(tier).await;
            let t0 = Instant::now();
            while self.a.probe_handshake_done(&self.pk_b) != Some(true) {
                assert!(t0.elapsed() < Duration::from_secs(5), "A latches too");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            self.a.promote_direct_probe(&self.pk_b);
            down.store(true, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(self.sweep().await, "the sweep that still heard the latch");

            // So long after A was heard last.
            let quiet = Duration::from_secs(match ends {
                Ends::InUse | Ends::Major => 9,
                Ends::Asked => 36,
                Ends::Stale => 61,
            });
            let e = self.by_node.get_mut(&self.nid).unwrap();
            assert_eq!(e.tier, tier, "promoted");
            e.since -= quiet + Duration::from_secs(heard_s);
            e.last_rx_at -= quiet;
            let asked = inits.load(Ordering::Relaxed);
            match ends {
                Ends::InUse => {
                    for _ in 0..2 {
                        assert!(self.send_and_sweep().await, "two bad ones");
                    }
                }
                Ends::Asked => {
                    assert!(self.sweep().await && self.by_node[&self.nid].poke.is_some());
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    // Three sweeps later.
                    let poke = self.by_node.get_mut(&self.nid).unwrap().poke.as_mut();
                    poke.unwrap().at -= 3 * FALLBACK_TICK;
                }
                Ends::Stale => {}
                Ends::Major => {
                    let poke = PokeArm {
                        at: Instant::now() - MAJOR_POKE_DEADLINE - Duration::from_secs(1),
                        from_major: true,
                    };
                    self.by_node.get_mut(&self.nid).unwrap().poke = Some(poke);
                }
            }
            assert!(!self.send_and_sweep().await, "given up: nobody answered");
            let asks = matches!(ends, Ends::Asked | Ends::InUse);
            assert!(!asks || inits.load(Ordering::Relaxed) > asked, "B asked");
            assert_eq!(self.kind(), Some(RelayKind::Derp));
            // The floor works, as in the field: A is there.
            self.b.test_latch_handshake_done(&self.pk_a);
            self.back_in(tier)
        }

        /// B dials a path that passes handshakes and loses `lost`, and the runtime's own
        /// sweep takes it into use on the latch. A goes where its runtime would: onto the
        /// path when B's keepalive reaches it there, and else it stays on `/derp`.
        /// `used`: the path carries both ways at first, and then loses `lost`. B's promote
        /// grace is over, and its sweep has found two bad ones. Whether A asks
        /// or sends over `/derp`, where B has no carrier for it: the signal of a follow.
        /// Its answer to what B's `/derp` floor asked before the dial is none.
        async fn dial(&mut self, tier: DirectTier, lost: Filter, used: bool) -> bool {
            while self.b_got.try_recv().is_ok() || self.a_got.try_recv().is_ok() {}
            if self.hop.is_none() {
                self.hop = Some(hop(self.sock_a.local_addr().unwrap()).await);
            }
            self.filter((!used).then_some(lost));
            self.latch(tier).await;
            // B's keepalive takes A onto the path, where it passes.
            let passes = used || lost == Filter::FromA;
            let t0 = Instant::now();
            let long = if passes { 5_000 } else { 50 };
            while self.a.probe_handshake_done(&self.pk_b) != Some(true)
                && t0.elapsed() < Duration::from_millis(long)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let a_came = self.a.probe_handshake_done(&self.pk_b) == Some(true);
            assert_eq!(a_came, passes, "A on the path");
            if a_came {
                self.a.promote_direct_probe(&self.pk_b);
            }
            let e = self.by_node.get_mut(&self.nid).unwrap();
            assert_eq!(e.tier, tier, "promoted");
            e.since = old();
            if used {
                assert!(self.send_and_sweep().await);
                for _ in 0..3 {
                    let got = tokio::time::timeout(Duration::from_secs(5), self.b_got.recv());
                    assert!(got.await.is_ok_and(|p| p.is_some()), "the path carries");
                }
                assert!(self.sweep().await, "it has seen all three");
                self.filter(Some(lost));
                self.a_relays_and_answers().await;
            }
            // A gives its answer to B's floor 0.5 s before it asks itself (#3618). The
            // sweeps are 5 s apart; here they are not.
            self.a.test_forget_answer(&self.pk_b);
            let before = self.a_derp_own.load(Ordering::Relaxed);
            for _ in 0..2 {
                assert!(self.send_and_sweep().await, "two bad ones");
            }
            self.a_derp_own.load(Ordering::Relaxed) > before
        }

        /// `dial`, and then what B does: the follow on A's frame, if there is one, and
        /// B's third bad sweep if that moved nothing. Which second from now is the first
        /// in which B may dial again.
        async fn dial_and_leave(&mut self, tier: DirectTier, lost: Filter, used: bool) -> u64 {
            let signal = self.dial(tier, lost, used).await;
            assert_eq!(signal, lost != Filter::FromA, "A's frame on /derp");
            if signal {
                let (_, moved) = self.follow(true).await;
                assert_eq!(moved, !self.rt.follow_mbb, "asked, it answers: stay");
                if moved {
                    return self.back_in(tier);
                }
            }
            assert!(!self.send_and_sweep().await, "given up at the third");
            assert_eq!(self.kind(), Some(RelayKind::Derp));
            self.back_in(tier)
        }

        /// `dial`, and no frame that asks: B's own third bad sweep is all there is. A's
        /// frame came inside the promote grace, or A left `/derp` for another relay.
        async fn dial_and_give_up(&mut self, tier: DirectTier, lost: Filter) {
            self.dial(tier, lost, false).await;
            assert!(!self.send_and_sweep().await, "given up at the third");
            assert_eq!(self.kind(), Some(RelayKind::Derp));
            if lost == Filter::FromA {
                // A is on the path. Its runtime would follow now, and answer on the relay.
                self.b.test_latch_handshake_done(&self.pk_a);
            }
            let t0 = Instant::now();
            while self.b.peer_handshake_done(&self.pk_a) != Some(true) {
                assert!(t0.elapsed() < Duration::from_secs(5), "A is on /derp");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// B dialled A on a LAN that carries both ways, and only B has something to say:
        /// three packets of `len` bytes in each sweep, on a path that takes none longer
        /// than `longest`. A's WireGuard answers in the sweeps that `answers` names, with
        /// an empty packet, and its firewall lets nothing else out. What it answers is
        /// B's data, or B's own ping, which is short. The sweep in which B gives the path
        /// up, and which second from then is the first in which it may dial again.
        async fn only_b_talks(
            &mut self,
            len: usize,
            longest: usize,
            answers: impl Fn(u32) -> bool,
        ) -> (u32, u64) {
            if self.hop.is_none() {
                self.hop = Some(hop(self.sock_a.local_addr().unwrap()).await);
            }
            // As a promoted probe leaves it.
            let latched = path::ProbeOutcome::Latched { latency_ms: None };
            self.rt.shadow(|s| {
                let now = Instant::now();
                s.mon
                    .on_probe_result(&self.nid, DirectTier::Lan, latched, true, now)
            });
            self.relay.as_mut().unwrap().forget(&self.nid);
            self.b_holds_a_on_lan(true).await;
            let narrow = self.hop.as_ref().unwrap().narrow.clone();
            narrow.store(longest, Ordering::Relaxed);
            let ping = synthetic_ipv4(IP_B, IP_A, b"ping");
            let data = synthetic_ipv4(IP_B, IP_A, &vec![0; len - 20]);
            for n in 1..=12 {
                for _ in 0..3 {
                    self.b.send_ip_packet(&data).await;
                }
                if answers(n) {
                    self.b.send_ip_packet(&ping).await;
                    self.a.send_to_peer(&self.pk_b, &[]).await;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
                while self.a_got.try_recv().is_ok() {}
                if !self.sweep().await {
                    narrow.store(0, Ordering::Relaxed);
                    return (n, self.back_in(DirectTier::Lan));
                }
            }
            panic!("never given up");
        }

        /// The address of A's that B's dials go to.
        fn ip(&self) -> Option<IpAddr> {
            let there = self.hop.as_ref().map(|h| h.addr);
            self.at.or(there).map(|at| at.ip())
        }

        /// Does B remember A's LAN address for lost data? Then no path that works is
        /// risked for it.
        fn remembers(&self) -> bool {
            self.kept_off() > 0
        }

        /// The first second from now in which B would risk a path that works for A's LAN
        /// address.
        fn kept_off(&self) -> u64 {
            let (lan, now) = (DirectTier::Lan, Instant::now());
            let below = path::Incumbent::Direct(DirectTier::Srflx);
            let ip = self.ip().expect("B dialled");
            let s = self.rt.path_shadow.lock().unwrap();
            (0..)
                .find(|s_| {
                    let at = now + Duration::from_secs(*s_);
                    !s.mon.passes_by(&self.nid, lan, ip, below, at)
                })
                .unwrap()
        }

        /// `secs` later, what B's walk dials if A advertises these addresses. The dial
        /// itself goes nowhere, and leaves no trace.
        async fn walks(
            &mut self,
            secs: u64,
            lan: &[&str],
            srflx: &[&str],
        ) -> Option<(DirectTier, String)> {
            let own = |list: &[&str]| list.iter().map(|e| e.to_string()).collect();
            let np = self.peers.get_mut(&self.nid).unwrap();
            (np.lan_endpoints, np.srflx_endpoints) = (own(lan), own(srflx));
            np.reachable = true;
            let np = np.clone();
            self.rt
                .shadow(|s| s.mon.test_age(Duration::from_secs(secs)));
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let me = Ipv4Addr::new(10, 1, 2, 9);
            let ctx = DirectCtx {
                socks: vec![(me, sock.clone())],
                my_ips: vec![me],
                wide_lans: vec![],
                endpoints: vec![],
                public_sock: None,
                punch: Some(("93.184.216.90:5555".into(), sock)),
                my_nat: None,
            };
            self.rt
                .install_peers(
                    &mut self.b,
                    &mut self.by_node,
                    &mut None,
                    &self.tun,
                    &[np],
                    Some(&ctx),
                    &mut self.probes,
                    &mut self.bq,
                    "test",
                )
                .await;
            let dial = self.probes.remove(&self.nid)?;
            self.b.drop_direct_probe(&self.pk_a).await;
            self.rt.shadow(|s| {
                s.mon.on_probe_aborted(&self.nid);
                s.mon.test_forget_attempts(&self.nid);
            });
            Some((dial.tier, dial.dst.to_string()))
        }

        /// A's first packet on a path of its own dial, from its LAN address.
        async fn a_dials_the_lan(&mut self) {
            let inb = crate::overlay::wg::DirectInbound {
                src: self.sock_a.local_addr().unwrap(),
                sock: self.sock_b.clone(),
                packet: test_genuine_init(&self.kp_a.secret, self.pk_b),
            };
            self.rt
                .handle_direct_inbound(
                    &mut self.b,
                    &mut self.by_node,
                    &mut self.relay,
                    &self.tun,
                    &self.peers,
                    &mut self.probes,
                    &mut self.bq,
                    inb,
                )
                .await;
        }

        /// B holds A on a path through both NATs, and it works.
        async fn b_holds_a_on_srflx(&mut self) {
            self.filter(None);
            self.b.remove_peer(&self.pk_a).await;
            self.a.remove_peer(&self.pk_b).await;
            self.b_holds_a_on_lan(true).await;
            self.by_node.get_mut(&self.nid).unwrap().tier = DirectTier::Srflx;
        }

        /// No follow of B's in the last 30 minutes, and no strike.
        fn long_quiet(&self) {
            self.rt.shadow(|s| s.mon.on_resume());
            assert_eq!(self.back_in(DirectTier::Lan), 0);
        }

        /// The first second from now in which B may try `tier` by itself, at the address
        /// that its dials go to.
        fn back_in(&self, tier: DirectTier) -> u64 {
            let ip = self.ip();
            let s = self.rt.path_shadow.lock().unwrap();
            let now = Instant::now();
            let relay = path::Incumbent::Relay;
            (0..)
                .find(|s_| {
                    let at = now + Duration::from_secs(*s_);
                    s.mon.eligible(&self.nid, tier, at)
                        && !ip.is_some_and(|ip| s.mon.passes_by(&self.nid, tier, ip, relay, at))
                })
                .unwrap()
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

    /// #5173 — both ends ask at the same age, so on a path of a 1 s round trip
    /// their initiations cross. `twice`: WireGuard's own 120 s rekey went out on
    /// both a moment before the sweep's question. `lost`: how many of B's
    /// initiations never arrive. The path is alive, so the carrier stays.
    async fn crossed_rekeys(twice: bool, lost: usize) {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        h.one_way.store(500, Ordering::Relaxed);
        h.lose.store(lost, Ordering::Relaxed);
        if twice {
            p.b.poke_handshake(&p.pk_a);
            p.a.poke_handshake(&p.pk_b);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        p.the_sweep_asks().await;
        p.a.poke_handshake(&p.pk_b);
        let since = p.by_node[&p.nid].since;
        // Two ticks that may ask again, and the one that judges, at 15.6 s. An answer
        // to the first of them has 3.4 s more than its round trip.
        for tick in 1..=3 {
            assert!(
                p.a_sends_then_sweep(2_200, 3).await,
                "twice={twice} lost={lost}: a live carrier was given up at tick {tick}"
            );
        }
        let e = &p.by_node[&p.nid];
        assert!(e.is_direct && e.since == since, "the same carrier");
        assert!(e.poke.is_none(), "the question was answered");
        assert_eq!(p.lan(), (0, true), "no strike, no holdoff");
        assert!(p.b_got.try_recv().is_ok(), "A's packets arrived");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crossed_rekeys_leave_a_live_carrier_alone() {
        crossed_rekeys(false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crossed_rekeys_and_a_lost_datagram_leave_a_live_carrier_alone() {
        crossed_rekeys(false, 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rekeys_that_cross_twice_leave_a_live_carrier_alone() {
        crossed_rekeys(true, 0).await;
    }

    /// #5173 — a path that brings A's packets and takes nothing back. They prove
    /// A's outbound, not B's, and neither do A's initiations. The carrier goes on
    /// the first sweep past the LAN deadline: B asks three times, and no repeat
    /// moves that deadline.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_only_brings_is_given_up_while_it_brings_data() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        h.deaf.store(true, Ordering::Relaxed);
        let (inits, before) = (h.inits.clone(), h.inits.load(Ordering::Relaxed));
        p.the_sweep_asks().await;
        // The sweep looks at 5, 10 and 15 s, and the deadline is at 12 s.
        for tick in 1..=3 {
            let since = Instant::now();
            p.a.poke_handshake(&p.pk_b);
            for _ in 0..500 {
                if p.b.peer_init_answered(&p.pk_a, since) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(p.b.peer_init_answered(&p.pk_a, since), "A's initiation");
            let kept = p.a_sends_then_sweep(1_000, 4).await;
            assert_eq!(kept, tick < 3, "tick {tick}");
        }
        assert_eq!(p.lan(), (0, true), "no strike: the rebuild is the evidence");
        assert_eq!(inits.load(Ordering::Relaxed) - before, 3, "questions");
    }

    /// #5173 — nothing answers B's question and nothing of A's crosses it, so
    /// boringtun still holds it and repeats it by itself, once in 5 s. A second one
    /// from the sweep would put two of ours on the path.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sweep_repeats_nothing_that_boringtun_still_holds() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        // B's first keepalive confirms A's session. Without it A initiates too, and
        // that is the case where the sweep does repeat.
        let t0 = Instant::now();
        while p.a.peer_handshake_done(&p.pk_b) != Some(true) {
            assert!(t0.elapsed() < Duration::from_secs(5), "B's keepalive");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        h.deaf.store(true, Ordering::Relaxed);
        let (inits, before) = (h.inits.clone(), h.inits.load(Ordering::Relaxed));
        p.the_sweep_asks().await;
        assert!(p.a_sends_then_sweep(200, 5).await, "5 s are no verdict");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(inits.load(Ordering::Relaxed) - before, 1, "questions");
    }

    /// #5173 — a relay is asked again too, once a tick and no sooner. A's own
    /// initiation came in after B's question, so boringtun repeats nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_on_a_relay_is_asked_again_once_a_tick() {
        /// The next handshake message B puts on the relay: 1 asks, 2 answers.
        async fn next(out: &mut mpsc::Receiver<OutboundFrame>, wait_ms: u64) -> Option<u8> {
            let wait = Duration::from_millis(wait_ms);
            let hs = async {
                loop {
                    let (_, frame) = out.recv().await.expect("the relay is open");
                    if let kind @ (1 | 2) = frame[32] {
                        return kind;
                    }
                }
            };
            tokio::time::timeout(wait, hs).await.ok()
        }
        let mut p = Pair::new().await;
        let (mux, mut out) = DerpMux::new([7; 32]);
        p.b_holds_a_on_relay(&mux);
        p.the_sweep_asks().await;
        assert_eq!(next(&mut out, 5_000).await, Some(1), "the question");
        let init = test_genuine_init(&p.kp_a.secret, p.pk_b);
        mux.deliver(&[&p.pk_a[..], &init].concat());
        assert_eq!(next(&mut out, 5_000).await, Some(2), "A's is answered");

        assert!(p.sweep().await);
        assert_eq!(next(&mut out, 300).await, None, "asked again too soon");
        let e = p.by_node.get_mut(&p.nid).unwrap();
        e.poke.as_mut().unwrap().at -= Duration::from_secs(5);
        assert!(p.sweep().await);
        assert_eq!(next(&mut out, 5_000).await, Some(1), "asked again");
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
        let (took, moved) = p.follow(true).await;
        assert!(moved);
        assert!(
            took >= FOLLOW_PROBE_AFTER && took < MAJOR_POKE_DEADLINE,
            "the carrier has 500 ms to answer, and a packet ends it: {took:?}"
        );
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false), "a strike and the holdoff");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
        assert!(p.b.probe_count() == 0 && p.b.peer_count() == 1);
    }

    /// #5213 — a blip under a pair that sends both ways. A's sweep comes first,
    /// and its floor reaches B a moment before B's own third bad sweep. B's carrier
    /// was as silent as A's, so A's word is no news: B books what its own give-up
    /// books. Where only B can dial, the holdoff is the time the pair stays relayed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_follower_whose_own_carrier_was_silent_books_its_own_penalty() {
        use DirectTier::*;
        let mut p = Pair::new().await;
        for tier in [Lan, Public, Srflx] {
            let own = p.blip(tier, Loss::Both, Release::This, true).await;
            assert_eq!(own, 60, "{tier:?}: B gave up first");
        }
        for mbb in [true, false] {
            p.rt.follow_mbb = mbb;
            for a in [Release::This, Release::Older(0), Release::Older(4)] {
                for tier in [Lan, Public, Srflx] {
                    p.long_quiet();
                    let s = p.blip(tier, Loss::Both, a, false).await;
                    assert_eq!(s, 60, "{tier:?}, A on {a:?}, ask first: {mbb}");
                }
            }
        }
    }

    /// #5213 — what makes a carrier silent by itself, condition by condition. The
    /// peer's packets are on `/derp` in every row, so the pair moves.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_carrier_is_silent_only_after_it_had_the_peers_packets() {
        // Seconds since B heard A at the frame, and the row's own fact.
        for (quiet_s, but, want) in [
            (8, "", 60),
            (6, "", 180),
            (8, "a packet waits for the next sweep", 180),
            (8, "it answered within the minute", 180),
            (8, "it never brought a packet", 180),
        ] {
            let mut p = Pair::new().await;
            p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
            p.b_holds_a_on_lan(true).await;
            let sent = synthetic_ipv4(IP_A, IP_B, b"used");
            if but != "it never brought a packet" {
                p.a.send_ip_packet(&sent).await;
                p.b_got.recv().await.unwrap();
            }
            assert!(p.sweep().await);
            let e = p.by_node.get_mut(&p.nid).unwrap();
            e.last_rx_at = Instant::now() - Duration::from_secs(quiet_s);
            if but == "a packet waits for the next sweep" {
                p.a.send_ip_packet(&sent).await;
                p.b_got.recv().await.unwrap();
            }
            if but == "it answered within the minute" {
                p.just_stayed();
            }
            let h = p.hop.as_ref().unwrap();
            h.down.store(true, Ordering::Relaxed);
            p.a_is_on_derp();
            let (_, moved) = p.follow(true).await;
            assert!(moved, "{quiet_s} s, {but}");
            assert_eq!(p.back_in(DirectTier::Lan), want, "{quiet_s} s, {but}");
        }
    }

    /// When B may dial again after each of ten losses in a row, if the first one
    /// costs its own 60 s, and if it does not.
    const FROM_60: [u64; 10] = [60, 180, 360, 720, 900, 900, 900, 900, 900, 900];
    const FROM_180: [u64; 10] = [180, 360, 720, 900, 900, 900, 900, 900, 900, 900];

    /// The same blip ten times. The first costs B its own 60 s. From the second on
    /// the path is one that goes again and again, and B holds it off for longer
    /// each time, whatever its own checks found in between.
    #[tokio::test(flavor = "multi_thread")]
    async fn ten_blips_climb_from_the_second_on() {
        let mut p = Pair::new().await;
        for (n, want) in FROM_60.iter().enumerate() {
            let s = p
                .blip(DirectTier::Public, Loss::Both, Release::This, false)
                .await;
            assert_eq!(s, *want, "blip {}", n + 1);
        }
        // An ordinary give-up of B's own between two follows changes nothing.
        p.long_quiet();
        for (b_first, want) in [(false, 60), (true, 60), (false, 180)] {
            let s = p
                .blip(DirectTier::Public, Loss::Both, Release::This, b_first)
                .await;
            assert_eq!(s, want, "B gave up first: {b_first}");
        }
    }

    /// #30, #31 — only A's packets are lost, and B only answers. Then B is as silent
    /// as on a dead path, never convicts its carrier, and is the one that dials. Ten
    /// losses in a row must not make it dial every minute.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_loss_towards_an_end_that_only_answers_climbs() {
        for mbb in [true, false] {
            let mut p = Pair::new().await;
            p.rt.follow_mbb = mbb;
            let mut got = [0; 10];
            for s in &mut got {
                *s = p
                    .blip(DirectTier::Public, Loss::FromA, Release::This, false)
                    .await;
            }
            assert_eq!(got, FROM_60, "ask first: {mbb}");
        }
    }

    /// #30, #31 — only B's packets are lost: B hears A until A gives up. A's word is
    /// then all B has, and a path like this one can pass the next handshake and fail
    /// again. So B holds direct off, and longer each time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_one_way_loss_still_holds_direct_off_and_climbs() {
        for mbb in [true, false] {
            let mut p = Pair::new().await;
            p.rt.follow_mbb = mbb;
            for (n, want) in FROM_180.iter().enumerate() {
                let s = p
                    .blip(DirectTier::Public, Loss::FromB, Release::This, false)
                    .await;
                assert_eq!(s, *want, "loss {}, ask first: {mbb}", n + 1);
            }
            // An older A is bare before its first frame. B hears nothing for that
            // long, and takes the carrier for a silent one. Once.
            p.long_quiet();
            for want in &FROM_60[..3] {
                let s = p
                    .blip(DirectTier::Public, Loss::FromB, Release::Older(8), false)
                    .await;
                assert_eq!(s, *want, "an older A, ask first: {mbb}");
            }
        }
    }

    /// B dials such a path six times in a row, on two tiers: when it may dial again
    /// after each. `mbb`: the frame is a question first, as before FR-139 it was not.
    async fn six_dials(mbb: bool, lost: Filter, used: bool) -> [u64; 6] {
        let mut got = [[0; 6]; 2];
        for (tier, got) in [DirectTier::Lan, DirectTier::Public].iter().zip(&mut got) {
            let mut p = Pair::new().await;
            p.rt.follow_mbb = mbb;
            for s in got.iter_mut() {
                *s = p.dial_and_leave(*tier, lost, used).await;
            }
            println!("ask first: {mbb}, lost: {lost:?}, used: {used}, {tier:?}: {got:?}");
            // A resume clears the slate, and what it cleared is not remembered. But that an
            // address lost data is (#3618).
            let known = got[1] == 900;
            p.long_quiet();
            let next = p.dial_and_leave(*tier, lost, used).await;
            assert_eq!(next, if known { 900 } else { got[0] });
        }
        assert_eq!(got[0], got[1], "both tiers");
        got[0]
    }

    /// #3618, #30, #31 — a path that passes handshakes and loses the data of both ends.
    /// A's frame asks, the path answers, and that is a `stay`. A moment later B's own
    /// sweep gives the path up. B waits longer after each dial, as it did when the frame
    /// alone moved the pair.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_passes_only_handshakes_is_dialled_less_and_less() {
        let old = six_dials(false, Filter::Both, false).await;
        assert_eq!(old, FROM_180[..6], "on the frame");
        let got = six_dials(true, Filter::Both, false).await;
        assert_eq!(got, old, "asked first");
    }

    /// A path that passes the handshake and the first packets, and then nothing, the next
    /// handshake included. Each dial latches, so the strikes of the one before are gone. A pair
    /// with nothing but its pings gives it up after 45 to 55 s by an unanswered question, which
    /// books nothing. One that is in use gives it up after about 20 s, for 60 s. So B dialled it
    /// again and again, for as long as the path stayed so. The second give-up within the hour
    /// holds the address, as where handshakes pass and data is lost (#3618).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_goes_dark_after_its_handshake_is_dialled_less_and_less() {
        let mut got = vec![];
        let (srflx, public) = (DirectTier::Srflx, DirectTier::Public);
        for (tier, ends) in [
            (srflx, Ends::Asked),
            (srflx, Ends::InUse),
            (public, Ends::Stale),
        ] {
            let mut p = Pair::new().await;
            for _ in 0..3 {
                got.push(p.dial_and_go_dark(tier, 0, ends).await);
            }
        }
        println!("B may dial again after: {got:?}");
        assert_eq!(
            [got[0], got[3], got[6]],
            [0, 60, 60],
            "once: a path can die of anything"
        );
        for n in [1, 2, 4, 5, 7, 8] {
            assert!((890..=900).contains(&got[n]), "dial {n}: {got:?}");
        }
    }

    /// A path that carried for a while and then died is dialled at once, as ever: that is a NAT
    /// that changed its port, or a VPN that came up, and the next dial is the repair.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_carried_and_then_died_is_dialled_at_once() {
        let mut p = Pair::new().await;
        for n in 1..=3 {
            let got = p.dial_and_go_dark(DirectTier::Srflx, 20, Ends::Asked).await;
            assert_eq!(got, 0, "dial {n}");
        }
    }

    /// B's own network changed, and the question of that change went unanswered: it is about the
    /// network that is gone. With the switch off (`ROOMLERD_OVERLAY_DATA_PROOF=0`) nothing is
    /// remembered either, and each dial costs what it did.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dark_path_is_not_remembered_for_a_change_of_our_own_or_with_the_switch_off() {
        for (ends, on) in [(Ends::Major, true), (Ends::Asked, false)] {
            let mut p = Pair::new().await;
            p.rt.data_proof = on;
            for n in 1..=3 {
                let got = p.dial_and_go_dark(DirectTier::Srflx, 0, ends).await;
                assert_eq!(got, 0, "{ends:?}, switch {on}, dial {n}");
            }
        }
    }

    /// A peer on an older release dials the dark path for as long as it lasts. B gives each one
    /// up, and answers the next one from its relay as before (#33). Its own dials wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_peer_that_goes_on_dialling_a_dark_path_is_answered_as_before() {
        let tier = DirectTier::Lan;
        let mut p = Pair::new().await;
        p.theirs = true;
        let mut got = vec![];
        for _ in 0..4 {
            got.push(p.dial_and_go_dark(tier, 0, Ends::Asked).await);
            p.a_dials_the_lan().await;
            let dial = p.probes.remove(&p.nid).expect("B answers A's dial");
            assert!(!dial.initiated && dial.tier == tier, "{got:?}");
            p.b.drop_direct_probe(&p.pk_a).await;
            p.rt.shadow(|s| s.mon.on_probe_aborted(&p.nid));
        }
        println!("B may dial by itself after: {got:?}");
    }

    /// #30, #33 — the holdoff is for B's own dials. A's is answered inside it, and the latch
    /// takes the pair onto the path: here with the holdoff at its 15 minutes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dial_of_the_peers_is_taken_into_use_inside_the_holdoff() {
        let tier = DirectTier::Lan;
        let mut p = Pair::new().await;
        let mut dials = p.b.take_direct_events().unwrap();
        let mux = p.mux_b.clone();
        p.b_holds_a_on_relay(&mux);
        p.by_node.get_mut(&p.nid).unwrap().relay_kind = Some(RelayKind::Derp);
        for _ in 0..5 {
            p.rt.book_follow(&p.nid, tier, false);
        }
        assert!(p.back_in(tier) >= 899, "B may not dial for 15 minutes");

        let b = p.sock_b.local_addr().unwrap();
        p.a.start_direct_probe(p.sock_a.clone(), p.pk_b, IP_B, b, true)
            .await;
        let inb = tokio::time::timeout(Duration::from_secs(5), dials.recv());
        let inb = inb.await.unwrap().expect("A's question");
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
        let t0 = Instant::now();
        while !p.by_node[&p.nid].is_direct {
            assert!(t0.elapsed() < Duration::from_secs(5), "no latch");
            tokio::time::sleep(Duration::from_millis(10)).await;
            p.rt.sweep_upgrade_probes(
                &mut p.b,
                &mut p.by_node,
                &mut p.relay,
                &p.tun,
                &p.peers,
                &mut p.probes,
                &mut p.bq,
                SweepCause::Latch,
            )
            .await;
        }
        assert!(!p.by_node[&p.nid].initiated, "A's dial");
        assert!(p.back_in(tier) >= 890, "and the holdoff still runs");
    }

    /// The same where only the data of the end that dials is lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_loses_the_dialling_ends_data_is_dialled_less_and_less() {
        let old = six_dials(false, Filter::FromB, false).await;
        assert_eq!(old, FROM_180[..6], "on the frame");
        let got = six_dials(true, Filter::FromB, false).await;
        assert_eq!(got, old, "asked first");
    }

    /// Two addresses of A's on two tiers, and what stands for a private or a public one.
    const LAN_1: &str = "10.1.2.3:1000";
    const LAN_2: &str = "10.1.2.4:1000";
    const SRFLX_1: &str = "93.184.216.34:1";

    /// #3618 — the LAN takes the first of A's addresses that is on a network of B's, and
    /// took it for ever, whatever became of the data. Lost once, it gets a second chance.
    /// Lost twice, it is the next address's turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lan_address_that_loses_data_twice_gives_way_to_the_next_one() {
        let (lan, both) = (DirectTier::Lan, [LAN_1, LAN_2]);
        for lost in [Filter::Both, Filter::FromB, Filter::FromA] {
            let mut p = Pair::new().await;
            p.at = Some(LAN_1.parse().unwrap());
            p.dial_and_give_up(lan, lost).await;
            assert_eq!(p.walks(59, &both, &[]).await, None, "{lost:?}: 60 s");
            let got = p.walks(2, &both, &[]).await;
            assert_eq!(got, Some((lan, LAN_1.into())), "{lost:?}: once more");
            p.dial_and_give_up(lan, lost).await;
            let got = p.walks(61, &both, &[]).await;
            assert_eq!(got, Some((lan, LAN_2.into())), "{lost:?}: the next one");
        }
    }

    /// #3618 — with no other address, the one that lost data twice is left alone for 15
    /// minutes. It was dialled every 90 s, 20 s without data each time.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_address_that_loses_data_twice_is_left_alone_for_a_quarter_of_an_hour() {
        for (tier, at) in [(DirectTier::Lan, LAN_1), (DirectTier::Srflx, SRFLX_1)] {
            let mut p = Pair::new().await;
            p.at = Some(at.parse().unwrap());
            let (lan, srflx): (&[&str], &[&str]) = match tier {
                DirectTier::Lan => (&[at], &[]),
                _ => (&[], &[at]),
            };
            let again = Some((tier, at.to_string()));
            p.dial_and_give_up(tier, Filter::Both).await;
            assert_eq!(p.walks(61, lan, srflx).await, again, "{tier:?}: once more");
            p.dial_and_give_up(tier, Filter::Both).await;
            assert_eq!(p.walks(61, lan, srflx).await, None, "{tier:?}: 61 s");
            let left = p.back_in(tier);
            assert!((830..=839).contains(&left), "{tier:?}: {left}");
        }
    }

    /// #3618 — a path that works is not risked for an address that lost data, for 15 minutes
    /// after each loss, the first one too: B dials no upgrade to it, and answers no dial of
    /// A's from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_works_is_not_risked_for_an_address_that_lost_data() {
        for losses in [1, 2] {
            let mut p = Pair::new().await;
            p.at = Some(LAN_1.parse().unwrap());
            for _ in 0..losses {
                p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
            }
            p.b_holds_a_on_srflx().await;
            assert_eq!(p.walks(61, &[LAN_1], &[SRFLX_1]).await, None, "61 s");
            let other = p.walks(1, &[LAN_1, LAN_2], &[SRFLX_1]).await;
            assert_eq!(other, Some((DirectTier::Lan, LAN_2.into())), "a new one");
            let left = p.kept_off();
            assert!((830..=838).contains(&left), "{losses}: {left}");
        }
    }

    /// #3618 — a path that A dialled and that loses data is asked and remembered like one of
    /// B's own. It costs A's dials nothing on a relay, which answers them all the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_the_peer_dialled_is_remembered_too() {
        let mut p = Pair::new().await;
        (p.at, p.theirs) = (Some(LAN_1.parse().unwrap()), true);
        p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        assert!(p.remembers(), "asked, and answered");
        p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        assert_eq!(p.walks(61, &[LAN_1], &[]).await, None, "held");
    }

    /// #3618 — an address waits on a relay that shook hands. One that did not carries
    /// nothing, and has 15 s to show that it will: a carrier that is given up leaves a new
    /// relay behind, and a walk can come in the same tick.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_address_waits_on_a_relay_that_reaches_nobody() {
        let mut p = Pair::new().await;
        p.at = Some(LAN_1.parse().unwrap());
        for _ in 0..2 {
            p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        }
        let lan = Some((DirectTier::Lan, LAN_1.to_string()));
        let mute = [
            (59, 44, None), // the 60 s of any failure are not over
            (2, 0, None),
            (1, 14, None),
            (1, 15, lan.clone()),
            (1, 44, lan),
        ];
        for (later, secs, want) in mute {
            p.b_holds_a_on_a_mute_relay(secs).await;
            let got = p.walks(later, &[LAN_1], &[]).await;
            assert_eq!(got, want, "mute for {secs} s");
        }
        p.b_holds_a_on_turn();
        assert_eq!(p.walks(1, &[LAN_1], &[]).await, None, "it shook hands");
        // It is replaced after 45 s, by one as new. A walk comes before that.
        let walk = REUPGRADE_EVERY_N_TICKS * FALLBACK_TICK;
        assert!(MUTE_RELAY_AFTER + walk <= crate::overlay::lifecycle::RELAY_HANDSHAKE_DEADLINE);
    }

    /// #3618 — a relay that worked and reaches nobody any more is replaced, after three bad
    /// sweeps if B sends and after 90 s if it does not. The new one never shook hands. So no
    /// address waits on it for long.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_address_waits_on_a_relay_that_has_died() {
        for (sends, at_most) in [(true, 4), (false, 1)] {
            let mut p = Pair::new().await;
            p.at = Some(LAN_1.parse().unwrap());
            for _ in 0..2 {
                p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
            }
            p.a.remove_peer(&p.pk_b).await;
            tokio::time::sleep(2 * DERP_ONE_WAY).await;
            assert!(p.sweep().await, "what A sent last is counted");
            assert_eq!(p.walks(61, &[LAN_1], &[]).await, None, "it still counts");
            let since = old();
            let e = p.by_node.get_mut(&p.nid).unwrap();
            e.since = since;
            if !sends {
                e.last_rx_at = Instant::now() - Duration::from_secs(91);
            }
            p.cooldown.clear();
            let mut sweeps = 0;
            while p.by_node[&p.nid].since == since {
                sweeps += 1;
                assert!(sweeps <= at_most, "B sends: {sends}");
                if sends {
                    p.send_and_sweep().await;
                } else {
                    p.sweep().await;
                }
            }
            assert_eq!(
                p.walks(1, &[LAN_1], &[]).await,
                None,
                "the new one may work"
            );
            p.by_node.get_mut(&p.nid).unwrap().since = old();
            let got = p.walks(1, &[LAN_1], &[]).await;
            assert_eq!(
                got,
                Some((DirectTier::Lan, LAN_1.into())),
                "B sends: {sends}"
            );
        }
    }

    /// #3618 — what `roomler why` says of an address that is held and carries the pair all
    /// the same, because A dialled it from there: nothing. On another path it says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_address_that_carries_the_pair_is_not_called_held() {
        let mut p = Pair::new().await;
        p.at = Some(LAN_1.parse().unwrap());
        for _ in 0..2 {
            p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        }
        let held = |p: &Pair| {
            let s = p.rt.path_shadow.lock().unwrap();
            let e = s.mon.explain(&p.nid, Instant::now());
            let t = e.tiers.iter().find(|t| t.tier == DirectTier::Lan).unwrap();
            t.lost_data.map(|(ip, _)| ip.to_string())
        };
        p.filter(None);
        p.b_holds_a_on_lan(true).await;
        assert_eq!(p.walks(61, &[LAN_1], &[SRFLX_1]).await, None);
        assert_eq!(held(&p), None, "it carries the pair");
        p.at = Some(LAN_2.parse().unwrap());
        p.b_holds_a_on_lan(true).await;
        assert_eq!(p.walks(1, &[LAN_1, LAN_2], &[SRFLX_1]).await, None);
        assert_eq!(held(&p).as_deref(), Some("10.1.2.3"), "the next one does");
        p.at = Some(LAN_1.parse().unwrap());
        p.b_holds_a_on_srflx().await;
        assert_eq!(p.walks(1, &[LAN_1], &[SRFLX_1]).await, None);
        assert_eq!(held(&p).as_deref(), Some("10.1.2.3"), "on another path");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dial_of_the_peers_from_an_address_that_lost_data_ends_no_path_that_works() {
        let mut p = Pair::new().await;
        p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        p.b_holds_a_on_srflx().await;
        p.rt.shadow(|s| s.mon.test_age(Duration::from_secs(61)));
        p.a_dials_the_lan().await;
        assert_eq!(p.by_node[&p.nid].tier, DirectTier::Srflx, "61 s");
        p.rt.shadow(|s| s.mon.on_network_changed());
        p.a_dials_the_lan().await;
        assert_eq!(p.by_node[&p.nid].tier, DirectTier::Lan, "another network");
    }

    /// B's rungs for an address that loses data, without a frame of A's.
    const HELD: [u64; 6] = [60, 900, 900, 900, 900, 900];

    /// Where only A's data is lost, A comes onto the path and sends nothing over
    /// `/derp`. B has no frame to go by, and asks by itself before it gives the path up
    /// (#3618).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_loses_the_other_ends_data_sends_no_frame() {
        let got = six_dials(true, Filter::FromA, false).await;
        assert_eq!(got, HELD);
        let old = six_dials(false, Filter::FromA, false).await;
        assert_eq!(old, [60; 6], "not where the frame alone moves the pair");
    }

    /// The same without a frame, whatever is lost: A's came inside the promote grace, or
    /// A is on another relay by now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_loses_data_is_held_without_a_frame() {
        for lost in [Filter::Both, Filter::FromB, Filter::FromA] {
            for (proof, want) in [(true, [60, 900, 900]), (false, [60; 3])] {
                if !proof && lost != Filter::Both {
                    continue;
                }
                let mut p = Pair::new().await;
                p.rt.data_proof = proof;
                let mut got = [0; 3];
                for s in &mut got {
                    p.dial_and_give_up(DirectTier::Lan, lost).await;
                    *s = p.back_in(DirectTier::Lan);
                }
                println!("no frame, lost: {lost:?}, switch {proof}: {got:?}");
                assert_eq!(got, want, "{lost:?}, switch {proof}");
                assert_eq!(p.remembers(), proof);
            }
        }
    }

    /// `ROOMLERD_OVERLAY_DATA_PROOF=0`: the four cells above, as they were before #3618.
    /// B takes the first address every time, dials it below a path that works, and
    /// answers A's dial from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_the_switch_off_an_address_that_loses_data_is_dialled_as_ever() {
        let (lan, one) = (DirectTier::Lan, Some((DirectTier::Lan, LAN_1.into())));
        let mut p = Pair::new().await;
        p.rt.data_proof = false;
        p.at = Some(LAN_1.parse().unwrap());
        for n in 1..=2 {
            p.dial_and_give_up(lan, Filter::Both).await;
            assert!(p.by_node[&p.nid].data_asked.is_none() && !p.remembers());
            assert_eq!(p.walks(59, &[LAN_1, LAN_2], &[]).await, None, "{n}");
            assert_eq!(p.walks(2, &[LAN_1, LAN_2], &[]).await, one, "{n}");
        }
        p.b_holds_a_on_srflx().await;
        assert_eq!(p.walks(1, &[LAN_1], &[SRFLX_1]).await, one, "an upgrade");
        let mut p = Pair::new().await;
        p.rt.data_proof = false;
        p.dial_and_give_up(lan, Filter::Both).await;
        p.b_holds_a_on_srflx().await;
        p.rt.shadow(|s| s.mon.test_age(Duration::from_secs(61)));
        p.a_dials_the_lan().await;
        assert_eq!(p.by_node[&p.nid].tier, lan, "A's dial");
    }

    /// On srflx the strikes choose where in the list a dial starts. From there on the first
    /// address that is not held is taken, and with a NAT that changes the port it is still
    /// the same address.
    #[tokio::test(flavor = "multi_thread")]
    async fn on_srflx_the_turn_goes_on_past_a_held_address() {
        let (srflx, two) = (DirectTier::Srflx, "93.184.216.35:1");
        let mut p = Pair::new().await;
        p.at = Some(SRFLX_1.parse().unwrap());
        for _ in 0..2 {
            p.dial_and_give_up(srflx, Filter::Both).await;
        }
        // Each `dial` latches, so this is the first strike: the second place is next.
        for (later, list, want) in [
            (61, vec![two, SRFLX_1], Some(two)),
            (0, vec![SRFLX_1, two], Some(two)),
            (0, vec![SRFLX_1, "93.184.216.34:77"], None),
            (0, vec![two, "93.184.216.34:77", SRFLX_1], Some(two)),
        ] {
            let got = p.walks(later, &[], &list).await;
            assert_eq!(got, want.map(|w| (srflx, w.to_string())), "{list:?}");
        }
    }

    /// Two peers behind one public address punch only where no LAN is between them
    /// (`srflx_hairpin_pointless`). A LAN address that is held is no such LAN.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_lan_address_leaves_the_punch_behind_one_nat() {
        let (lan, here) = (DirectTier::Lan, "93.184.216.90:7");
        let mut p = Pair::new().await;
        p.at = Some(LAN_1.parse().unwrap());
        p.dial_and_give_up(lan, Filter::Both).await;
        let got = p.walks(61, &[LAN_1], &[here]).await;
        assert_eq!(got, Some((lan, LAN_1.into())), "once more");
        p.dial_and_give_up(lan, Filter::Both).await;
        let got = p.walks(61, &[LAN_1], &[here]).await;
        assert_eq!(got, Some((DirectTier::Srflx, here.into())));
        let got = p.walks(1, &[LAN_1, LAN_2], &[here]).await;
        assert_eq!(got, Some((lan, LAN_2.into())), "a LAN of another address");
    }

    /// With no carrier at all a held address is better than none. And a punch that has not
    /// shaken hands yet carries nothing: a walk meanwhile does not take another address for
    /// a change of A's, and dials no other one.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_carrier_nothing_is_held() {
        let (srflx, two) = (DirectTier::Srflx, "93.184.216.35:1");
        let mut p = Pair::new().await;
        p.at = Some(SRFLX_1.parse().unwrap());
        for _ in 0..2 {
            p.dial_and_give_up(srflx, Filter::Both).await;
        }
        assert_eq!(p.walks(61, &[], &[SRFLX_1]).await, None, "on a relay");
        p.b.remove_peer(&p.pk_a).await;
        p.by_node.clear();
        for n in 1..=3 {
            // The first strike: the second place of the list.
            assert_eq!(p.walks(1, &[], &[two, SRFLX_1]).await, None, "a punch");
            let e = &p.by_node[&p.nid];
            let at = e.carrier_dst.map(|dst| dst.to_string());
            assert_eq!((e.tier, at.as_deref()), (srflx, Some(SRFLX_1)), "walk {n}");
        }
    }

    /// #3618 — a punch that has just gone out holds no address of another tier either: only a
    /// relay gets 15 s to shake hands.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_address_waits_on_a_punch_that_is_still_open() {
        let mut p = Pair::new().await;
        p.at = Some(LAN_1.parse().unwrap());
        for _ in 0..2 {
            p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        }
        p.b.remove_peer(&p.pk_a).await;
        p.by_node.clear();
        assert_eq!(p.walks(61, &[], &[SRFLX_1]).await, None, "a punch");
        assert_eq!(p.by_node[&p.nid].tier, DirectTier::Srflx);
        assert_eq!(p.b.peer_handshake_done(&p.pk_a), Some(false));
        let got = p.walks(1, &[LAN_1], &[SRFLX_1]).await;
        assert_eq!(got, Some((DirectTier::Lan, LAN_1.into())));
    }

    /// A comes back with another overlay address, or with another key. The walk that hears of
    /// it takes B's carrier down first, so there is none that a held address could wait on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_with_a_new_name_is_dialled_where_it_lost_data() {
        for new_key in [false, true] {
            let mut p = Pair::new().await;
            p.at = Some(LAN_1.parse().unwrap());
            for _ in 0..2 {
                p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
            }
            assert_eq!(p.walks(61, &[LAN_1], &[]).await, None, "on a relay");
            let np = p.peers.get_mut(&p.nid).unwrap();
            if new_key {
                np.wg_public_key = WgKeypair::generate().public_base64();
            } else {
                np.overlay_ip = "100.65.9.77".into();
            }
            assert_eq!(p.walks(0, &[LAN_1], &[]).await, None, "no upgrade");
            let e = &p.by_node[&p.nid];
            let at = e.carrier_dst.map(|dst| dst.to_string());
            let got = (e.tier, at.as_deref());
            assert_eq!(got, (DirectTier::Lan, Some(LAN_1)), "new key: {new_key}");
        }
    }

    /// Our own network changed: the address is dialled as an upgrade at once. It loses data
    /// again, and is held at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_our_network_gives_an_address_one_more_try() {
        let one = Some((DirectTier::Lan, LAN_1.to_string()));
        let changes: [fn(&mut PathShadow); 2] = [
            |s| s.mon.on_network_changed(),
            |s| s.mon.on_local_rebuild(&[]),
        ];
        for change in changes {
            let mut p = Pair::new().await;
            p.at = Some(LAN_1.parse().unwrap());
            p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
            p.b_holds_a_on_srflx().await;
            assert_eq!(p.walks(61, &[LAN_1], &[SRFLX_1]).await, None);
            p.rt.shadow(change);
            assert!(!p.remembers());
            assert_eq!(p.walks(0, &[LAN_1], &[SRFLX_1]).await, one, "at once");
            p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
            assert_eq!(p.walks(61, &[LAN_1], &[]).await, None, "and held at once");
            let left = p.back_in(DirectTier::Lan);
            assert!((830..=839).contains(&left), "{left}");
        }
    }

    /// A is on a release that does not know the rule, and dials the address every 90 s. B
    /// remembers what it lost there, and its own next dial does not move for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dial_of_the_peers_that_loses_data_does_not_prolong_the_hold() {
        let lan = DirectTier::Lan;
        let mut p = Pair::new().await;
        for (theirs, later, want) in [
            (true, 0, 60),
            (true, 61, 900),
            (true, 30, 870),
            (false, 30, 900),
        ] {
            p.rt.shadow(|s| s.mon.test_age(Duration::from_secs(later)));
            p.dial(lan, Filter::Both, false).await;
            p.by_node.get_mut(&p.nid).unwrap().initiated = !theirs;
            assert!(!p.send_and_sweep().await, "given up at the third");
            let got = p.back_in(lan);
            let what = format!("theirs {theirs}, {later} s later: {got}");
            assert!((want - 9..=want).contains(&got), "{what}");
        }
    }

    /// What `roomler why` reads: the address is in the row of its own tier, and the pair has
    /// no `relayed_instead`, because A never relayed.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_view_names_the_address_that_is_held() {
        let mut p = Pair::new().await;
        p.at = Some(LAN_1.parse().unwrap());
        let (tx, rx) = tokio::sync::watch::channel(Default::default());
        p.rt.peer_view = Some(tx);
        for _ in 0..2 {
            p.dial_and_give_up(DirectTier::Lan, Filter::Both).await;
        }
        assert_eq!(p.walks(61, &[LAN_1], &[]).await, None);
        p.rt.publish_view("100.65.9.2", &p.by_node, &p.peers, &p.probes, None, &p.b);
        let view = rx.borrow().clone();
        let why = view.peers[0]
            .why
            .clone()
            .expect("the decision is in the view");
        assert_eq!(
            (why.relayed_instead_s, why.relayed_instead_strikes),
            (None, 0)
        );
        for t in &why.tiers {
            let held = t.tier == "lan";
            let by = held.then_some("loses-data");
            assert_eq!(t.blocked_by.as_deref(), by, "{t:?}");
            assert_eq!(t.lost_data_ip.as_deref(), held.then_some("10.1.2.3"));
            assert_eq!(t.lost_data_s.is_some_and(|s| s > 830), held, "{t:?}");
        }
    }

    /// The path carries both ways and A is late onto it: B has asked by then. It gives
    /// nothing up sooner for that, and books nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_comes_late_onto_a_good_path_costs_nothing() {
        let mut p = Pair::new().await;
        p.dial(DirectTier::Lan, Filter::FromB, false).await;
        assert!(p.by_node[&p.nid].data_asked.is_some(), "B asked");
        p.filter(None);
        let t0 = Instant::now();
        while p.a.probe_handshake_done(&p.pk_b) != Some(true) {
            assert!(t0.elapsed() < Duration::from_secs(5), "A never came");
            let hello = synthetic_ipv4(IP_B, IP_A, b"b");
            p.b.send_ip_packet(&hello).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        p.a.promote_direct_probe(&p.pk_b);
        for _ in 0..4 {
            assert!(p.send_and_sweep().await, "kept");
        }
        assert_eq!(p.lan(), (0, true), "no strike, no holdoff");
        assert!(!p.remembers());
    }

    /// A question that nothing answered is no sign of a path that passes handshakes. B's
    /// third bad sweep costs its own 60 s, and is not remembered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_give_up_whose_own_question_went_unanswered_is_a_plain_one() {
        let mut p = Pair::new().await;
        p.dial(DirectTier::Lan, Filter::Both, false).await;
        p.hop.as_ref().unwrap().down.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(50)).await;
        p.by_node.get_mut(&p.nid).unwrap().bad_sweeps = 1;
        assert!(p.send_and_sweep().await, "the second bad one, and it asks");
        assert!(!p.send_and_sweep().await, "given up at the third");
        assert_eq!(p.back_in(DirectTier::Lan), 60);
        assert!(!p.remembers());
    }

    /// The network changed between the answer and the give-up. The answer is about
    /// another path, whoever asked: a frame of A's, or B itself. An address that comes or
    /// goes on some adapter is no such change, and voids nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_major_change_voids_what_was_asked_before_it() {
        let (major, addr) = (ForcedPoke::Major, ForcedPoke::AddrIface);
        for (change, frame, proof, want) in [
            (major, true, true, 60),
            (major, false, true, 60),
            (major, true, false, 180),
            (addr, false, true, 60),
        ] {
            let mut p = Pair::new().await;
            p.rt.data_proof = proof;
            p.dial(DirectTier::Lan, Filter::Both, false).await;
            if frame {
                assert!(!p.follow(true).await.1, "it answered: stay");
            }
            let packet = synthetic_ipv4(IP_B, IP_A, b"b");
            p.b.send_ip_packet(&packet).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            assert!(!p.sweep_after(change).await, "given up");
            let what = format!("frame {frame}, switch {proof}");
            assert_eq!(p.back_in(DirectTier::Lan), want, "{what}");
            assert_eq!(p.remembers(), change == addr, "{what}");
            let next = p.rt.book_follow(&p.nid, DirectTier::Lan, true);
            assert_eq!(next == "own-penalty", proof, "{what}: the frame's holdoff");
        }
    }

    /// B asks a direct carrier, and nothing beside a question that is open: the answer to
    /// that one would be taken for its own. A relay is not asked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_is_not_asked_nor_a_carrier_that_is_being_asked() {
        let mut p = Pair::new().await;
        p.dial(DirectTier::Lan, Filter::Both, false).await;
        tokio::time::sleep(Duration::from_millis(50)).await; // the answer is in
        let e = p.by_node.get_mut(&p.nid).unwrap();
        assert!(e.data_asked.take().is_some(), "B asked");
        e.bad_sweeps = 1;
        e.poke = Some(PokeArm {
            at: Instant::now(),
            from_major: false,
        });
        assert!(p.send_and_sweep().await);
        let e = &p.by_node[&p.nid];
        assert_eq!((e.bad_sweeps, e.data_asked), (2, None), "one is open");
        assert!(!p.send_and_sweep().await, "given up at the third");

        assert_eq!(p.kind(), Some(RelayKind::Derp));
        let t0 = Instant::now();
        while p.b.peer_handshake_done(&p.pk_a) != Some(true) {
            assert!(t0.elapsed() < Duration::from_secs(5), "no handshake");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let packet = synthetic_ipv4(IP_B, IP_A, b"b");
        p.b.send_ip_packet(&packet).await;
        let e = p.by_node.get_mut(&p.nid).unwrap();
        e.since = old();
        e.bad_sweeps = 1;
        assert!(p.sweep().await);
        assert!(!p.b.peer_brought_data(&p.pk_a), "nothing yet");
        let e = &p.by_node[&p.nid];
        assert_eq!((e.bad_sweeps, e.data_asked), (2, None), "a relay");
    }

    /// What B's own question says is about the one-way count. A carrier that goes for
    /// another reason, here a rekey that nothing answered, books what it always did.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_carrier_that_dies_of_something_else_is_not_remembered() {
        let mut p = Pair::new().await;
        p.dial(DirectTier::Lan, Filter::Both, false).await;
        tokio::time::sleep(Duration::from_millis(50)).await; // the answer is in
        let e = p.by_node.get_mut(&p.nid).unwrap();
        assert!(e.data_asked.is_some(), "B asked");
        e.poke = Some(PokeArm {
            at: Instant::now(),
            from_major: true,
        });
        tokio::time::sleep(crate::overlay::lifecycle::MAJOR_POKE_DEADLINE).await;
        assert!(!p.send_and_sweep().await, "the rekey went unanswered");
        assert_eq!(p.back_in(DirectTier::Lan), 0, "which books no penalty");
        assert!(!p.remembers());
    }

    /// Nothing answers the overlay's own echo since #425, and a peer on rc.346 or rc.347
    /// that believes the claim gives good carriers up.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_join_claims_no_echo() {
        let join = Pair::new().await.rt.make_join(Vec::new());
        let ClientMsg::OverlayJoin {
            supports_overlay_echo,
            ..
        } = join
        else {
            panic!("no join: {join:?}");
        };
        assert!(!supports_overlay_echo);
    }

    /// In real time, with the sweeps where they leave the least room: 8, 13 and 18 s after
    /// B's dial. B's first packet is there in the timer tick in which A's WireGuard answered
    /// the handshake, as on any LAN, and such a packet is never answered by itself. B then
    /// sends one a sweep. A's WireGuard speaks up at 10 s, before B would ask, so B asks
    /// nothing. An A that answers keeps the path. One whose firewall drops the answer costs
    /// what it always did, and is not remembered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_healthy_peer_is_never_asked() {
        let cell = |answers: bool| async move {
            let mut p = Pair::new().await;
            p.at = Some(LAN_1.parse().unwrap());
            p.b_holds_a_on_lan(true).await;
            let packet = synthetic_ipv4(IP_B, IP_A, b"one a sweep");
            let t0 = Instant::now();
            p.b.send_ip_packet(&packet).await;
            p.by_node.get_mut(&p.nid).unwrap().since = t0;
            for at in [3_000, 8_050, 13_050, 18_050] {
                let until = Duration::from_millis(at);
                tokio::time::sleep(until.saturating_sub(t0.elapsed())).await;
                let spoke = if answers { at > 3_000 } else { at > 10_000 };
                assert_eq!(p.b.peer_brought_data(&p.pk_a), spoke, "at {at}");
                if !p.sweep().await {
                    assert!(!p.remembers());
                    return Some(at);
                }
                assert!(p.by_node[&p.nid].data_asked.is_none(), "asked at {at}");
                p.b.send_ip_packet(&packet).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                while p.a_got.try_recv().is_ok() {
                    if answers {
                        p.a.send_ip_packet(&synthetic_ipv4(IP_A, IP_B, b"yes"))
                            .await;
                    }
                }
            }
            assert_eq!(p.lan(), (0, true), "no strike, no holdoff");
            None
        };
        let got = tokio::join!(cell(true), cell(false));
        assert_eq!(got, (None, Some(18_050)));
    }

    /// An empty packet of A's is no packet to the one-way count, and proof enough that
    /// the path does not only pass handshakes. So two pairs that A's firewall leaves
    /// without an answer cost what they always did, at the same sweep, however often:
    /// one whose path works, and one whose path loses long packets. No sign that comes
    /// back tells the two apart. In the second, the empty packet answers B's own ping,
    /// and an A that is let stay for it never gets a long packet again (#3618).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_answers_with_empty_packets_only_is_given_up_as_ever() {
        for (len, longest) in [(100, 0), (1200, 600)] {
            for proof in [true, false] {
                for answers in [|n: u32| n == 1, |n: u32| n == 3, |_: u32| true] {
                    let mut p = Pair::new().await;
                    p.rt.data_proof = proof;
                    for round in 1..=2 {
                        let got = p.only_b_talks(len, longest, answers).await;
                        let what = format!("{len} B, switch {proof}, round {round}");
                        assert_eq!(got, (3, 60), "{what}");
                    }
                    assert!(!p.remembers());
                }
            }
        }
    }

    /// #5213 — a path that carried both ways first. The first loss costs B its own 60 s,
    /// as a blip does, and it climbs from the second on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_carried_first_climbs_from_the_second_loss_on() {
        let got = six_dials(true, Filter::Both, true).await;
        assert_eq!(got, FROM_60[..6]);
    }

    /// B's sweep can come between the path's answer and the look that reads it as a
    /// `stay`: the runtime looks every 100 ms. The follow is about a carrier that is
    /// gone then, and books nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_give_up_between_the_answer_and_the_verdict_holds_direct_off() {
        let mut p = Pair::new().await;
        assert!(p.dial(DirectTier::Lan, Filter::Both, false).await);
        let asked = Instant::now();
        assert!(!p.stray_frame().await && !p.probes.is_empty());
        while !p.b.peer_initiator_hs_answered(&p.pk_a, asked) {
            assert!(asked.elapsed() < Duration::from_secs(5), "no answer");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!p.send_and_sweep().await, "given up at the third");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
        assert!(!p.look().await && p.probes.is_empty());
        assert_eq!(p.back_in(DirectTier::Lan), 180, "booked once");
    }

    /// The same while a second follow is out, which does not believe the path's answer.
    /// The first one's still counts, and the second then moves the pair and books nothing
    /// on top.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_give_up_under_a_second_follow_is_booked_once() {
        let mut p = Pair::new().await;
        assert!(p.dial(DirectTier::Lan, Filter::Both, false).await);
        assert!(!p.follow(true).await.1, "it answered: stay");
        p.cooldown.clear();
        assert!(!p.stray_frame().await && !p.probes.is_empty());
        assert!(!p.send_and_sweep().await, "given up at the third");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
        p.settle(true).await;
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.back_in(DirectTier::Lan), 180, "booked once");
    }

    /// The peer's own initiation is the answer, over a path that takes nothing back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_give_up_after_the_peers_own_initiation_holds_direct_off() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        h.deaf.store(true, Ordering::Relaxed);
        h.one_way.store(100, Ordering::Relaxed); // the initiation is on its way
        p.a_restarts().await;
        assert!(!p.follow(true).await.1, "it initiated: stay");
        assert!(p.send_and_sweep().await && p.send_and_sweep().await);
        assert!(!p.send_and_sweep().await, "given up at the third");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
    }

    /// The restart that the question is for: A stayed, and its packets come. Nothing is
    /// booked, by the `stay` or by the sweeps after it. A path that then dies both ways
    /// costs B its own 60 s, also within the minute, and leaves #5213's one cheap follow.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stay_that_was_right_books_nothing() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let (took, moved) = p.follow(false).await;
        assert!(!moved && took < FOLLOW_PROBE_AFTER, "{took:?}");
        for _ in 0..4 {
            assert!(p.send_and_sweep().await);
        }
        assert_eq!(p.lan(), (0, true), "no strike, no holdoff");
        p.hop.as_ref().unwrap().down.store(true, Ordering::Relaxed);
        assert!(p.send_and_sweep().await && p.send_and_sweep().await);
        assert!(!p.send_and_sweep().await, "given up at the third");
        assert_eq!(p.back_in(DirectTier::Lan), 60);
        let next = p.rt.book_follow(&p.nid, DirectTier::Lan, true);
        assert_eq!(next, "own-penalty");
    }

    /// A path that stops answering after the `stay` is no path that passes handshakes:
    /// B's own question convicts it, which books nothing, as ever.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_carrier_that_stops_answering_after_a_stay_books_nothing() {
        let mut p = Pair::new().await;
        assert!(p.dial(DirectTier::Lan, Filter::Both, false).await);
        assert!(!p.follow(true).await.1, "it answered: stay");
        p.hop.as_ref().unwrap().down.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let poke = PokeArm {
            at: Instant::now(),
            from_major: true,
        };
        p.by_node.get_mut(&p.nid).unwrap().poke = Some(poke);
        tokio::time::sleep(MAJOR_POKE_DEADLINE + Duration::from_millis(50)).await;
        assert!(!p.sweep().await, "convicted");
        assert_eq!(p.back_in(DirectTier::Lan), 0);
    }

    /// A `stay` older than [`FOLLOW_STAY_MEMORY`] says nothing of a give-up now, and a
    /// question that nothing answered never was one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_give_up_long_after_a_stay_or_with_no_answer_is_a_plain_one() {
        for old_stay in [true, false] {
            let mut p = Pair::new().await;
            assert!(p.dial(DirectTier::Lan, Filter::Both, false).await);
            if old_stay {
                assert!(!p.follow(true).await.1, "it answered: stay");
                p.age_the_frame(FOLLOW_STAY_MEMORY);
            } else {
                p.hop.as_ref().unwrap().down.store(true, Ordering::Relaxed);
                assert!(!p.stray_frame().await && !p.probes.is_empty());
            }
            assert!(!p.send_and_sweep().await, "given up at the third");
            assert_eq!(p.back_in(DirectTier::Lan), 60, "an old stay: {old_stay}");
        }
    }

    /// A carrier that never finished a handshake told B nothing of A. It is left at
    /// once, and booked as its own deadline books it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_carrier_that_never_handshook_books_its_own_penalty() {
        let mut p = Pair::new().await;
        let nobody = "127.0.0.1:9".parse().unwrap();
        p.b.add_direct_peer(p.sock_b.clone(), p.pk_a, IP_A, nobody, true)
            .await;
        let carrier = Installed::base(p.pk_a, IP_A, DirectTier::Public, Instant::now());
        p.by_node.insert(p.nid, carrier);
        // Not a promoted one: those are latched, and have the grace.
        p.by_node.get_mut(&p.nid).unwrap().since = old();
        assert!(p.stray_frame().await, "followed on the frame");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.back_in(DirectTier::Public), 60);
    }

    /// AC3, idle: with no packet to go by, the unanswered question decides.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_peer_that_left_is_followed_at_the_deadline() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        let (took, moved) = p.follow(false).await;
        assert!(moved);
        assert!(
            took >= MAJOR_POKE_DEADLINE && took < Duration::from_secs(4),
            "the carrier has 2 s to answer: {took:?}"
        );
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false));
    }

    /// Neither path answers: the probe goes, the carrier and its record stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_follow_nobody_answers_books_nothing() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.stray_frame().await;
        assert!(
            p.by_node[&p.nid].is_direct,
            "nobody is on /derp, and the pair went there"
        );
        p.age_follow(FOLLOW_PROBE_AFTER);
        assert!(!p.look().await);
        assert_eq!(p.b.probe_count(), 1, "the way out is ready");
        p.age_follow(STAMP_PROBE_DEADLINE);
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
        p.stray_frame().await;
        assert_eq!(p.kind(), Some(RelayKind::Turn), "TURN carries the pair");
        assert_eq!(p.b.probe_count(), 1, "and the probe went out at once");
        // Its initiation is gone before the next follow sends one. Otherwise the
        // two race, and A does not answer the live one if the other was first.
        while p.derp_sent.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(DERP_ONE_WAY).await;
        p.a_is_on_derp();
        p.probes.clear();
        p.cooldown.clear();
        let (took, moved) = p.follow(false).await;
        assert!(moved && took < MAJOR_POKE_DEADLINE, "took {took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (0, true));
    }

    /// A LAN that passes handshakes and drops data. The peer left it and answers
    /// the question there all the same, on a shadow probe, which takes it back.
    /// That buys one `stay`, not one a frame: when it relays again, the pair
    /// moves on its packets before the question can take it back once more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_relays_again_after_a_stay_is_followed() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(true).await;
        p.a_is_on_derp();
        p.a_answers_the_lan_on_a_probe().await;
        let (_, moved) = p.follow(true).await;
        assert!(!moved && p.by_node[&p.nid].is_direct, "it answered: stay");

        // Its health check gave the LAN up again.
        p.a_is_on_derp();
        p.a_answers_the_lan_on_a_probe().await;
        p.cooldown.clear();
        let (took, moved) = p.follow(true).await;
        assert!(moved, "it kept relaying: the answer proved nothing");
        assert!(took < FOLLOW_ASK_LATE, "on its packets, not after {took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false), "a strike and the holdoff");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
    }

    /// The same minute, and the LAN is really dead, under a peer with nothing
    /// to send. Its silence still says so, though its answer would say nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lan_that_dies_after_a_stay_is_left_without_a_packet() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        p.just_stayed();
        let (took, moved) = p.follow(false).await;
        assert!(moved, "still on the dead LAN after {took:?}");
        let at = FOLLOW_ASK_LATE + MAJOR_POKE_DEADLINE;
        assert!(took >= at && took < at + Duration::from_secs(2), "{took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false), "a strike and the holdoff");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
    }

    /// The same minute, on a LAN that works: a peer that restarted a second
    /// time (`a_asks_too` = false), or one whose own follow is out as well. Neither
    /// end left, so neither moves, and B says one thing on `/derp`: a second
    /// initiation could find a peer on an older release past its promote grace.
    async fn stays_again(a_asks_too: bool) {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(true).await;
        let since = p.by_node[&p.nid].since;
        if a_asks_too {
            p.a_probes_on_derp().await;
        }
        p.just_stayed();
        let (took, moved) = p.follow(false).await;
        assert!(!moved, "two ends that never moved followed each other");
        assert!(took < Duration::from_secs(5), "{took:?}");
        let e = &p.by_node[&p.nid];
        assert!(e.is_direct && e.since == since, "the same carrier");
        assert_eq!(p.lan(), (0, true), "no strike, no holdoff");
        assert_eq!(p.b.probe_count(), 0);
        if !a_asks_too {
            assert_eq!(p.derp_sent.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_restart_within_the_minute_moves_nothing() {
        stays_again(false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_ends_that_stayed_do_not_follow_each_other() {
        stays_again(true).await;
    }

    /// One lost question is not a dead carrier. A's own follow is out too, so
    /// the `/derp` probe latches, and B has only its LAN to tell it better.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_lost_question_is_asked_again() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        p.a_probes_on_derp().await;
        p.hop.as_ref().unwrap().lose.store(1, Ordering::Relaxed);
        let (took, moved) = p.follow(false).await;
        assert!(!moved, "one lost datagram moved the pair");
        assert!(took < MAJOR_POKE_DEADLINE, "{took:?}");
        assert!(p.by_node[&p.nid].is_direct);
        assert_eq!(p.lan(), (0, true));
    }

    /// A restart over a slow direct path. The peer sits on its `/derp` floor until
    /// its own handshake is through, so its packets are there before the carrier
    /// can answer the question. Its initiation says that it wants this carrier,
    /// and takes it into use on our answer: to leave now is to split the pair.
    async fn restart_over(rtt_ms: u64) {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let since = p.by_node[&p.nid].since;
        let one_way = &p.hop.as_ref().unwrap().one_way;
        one_way.store(rtt_ms / 2, Ordering::Relaxed);
        p.a_restarts().await;
        tokio::time::sleep(DERP_ONE_WAY).await;
        let (_, moved) = p.follow(true).await;
        assert!(!moved, "{rtt_ms} ms: left a carrier the peer initiated on");
        let e = &p.by_node[&p.nid];
        assert!(e.is_direct && e.since == since, "{rtt_ms} ms");
        assert_eq!(p.lan(), (0, true), "{rtt_ms} ms: no strike, no holdoff");

        // And A gets there: its handshake completes on the carrier B kept.
        let t0 = Instant::now();
        while p.a.probe_handshake_done(&p.pk_b) == Some(false) {
            assert!(t0.elapsed() < Duration::from_secs(5), "{rtt_ms} ms: split");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        p.a.promote_direct_probe(&p.pk_b);
        let pkt = synthetic_ipv4(IP_A, IP_B, b"back on the direct path");
        assert!(p.a.send_ip_packet(&pkt).await);
        let arrives = async { while p.b_got.recv().await.unwrap() != pkt {} };
        let got = tokio::time::timeout(Duration::from_secs(5), arrives).await;
        assert!(got.is_ok(), "{rtt_ms} ms: nothing arrives");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_over_a_slow_direct_path_moves_nothing() {
        tokio::join!(restart_over(700), restart_over(850), restart_over(1_000));
    }

    /// The path that brings the peer's initiation takes nothing back. The peer
    /// stays on `/derp`, and its next frame moves the pair, on its packets.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_that_only_brings_is_left_on_the_next_frame() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        h.deaf.store(true, Ordering::Relaxed);
        h.one_way.store(100, Ordering::Relaxed); // the initiation is on its way
        p.a_restarts().await;
        let (_, moved) = p.follow(true).await;
        assert!(!moved && p.by_node[&p.nid].is_direct, "it initiated: stay");
        p.cooldown.clear();
        let (took, moved) = p.follow(true).await;
        assert!(moved && took < FOLLOW_ASK_LATE, "{took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.lan(), (1, false), "a strike and the holdoff");
        assert_eq!(p.back_in(DirectTier::Lan), 180);
    }

    /// An initiation from before the frame says nothing about now: whichever end
    /// opened the session sent one. The peer has left since, so the pair moves.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_initiation_from_before_the_frame_is_no_stay() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let t0 = Instant::now();
        p.a.poke_handshake(&p.pk_b);
        while !p.b.peer_init_answered(&p.pk_a, t0) {
            assert!(t0.elapsed() < Duration::from_secs(5), "A never initiated");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        p.hop.as_ref().unwrap().deaf.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(50)).await;
        p.a_is_on_derp();
        let (took, moved) = p.follow(true).await;
        assert!(moved, "an old initiation kept the pair on a carrier A left");
        assert!(took < MAJOR_POKE_DEADLINE, "on its packets: {took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
    }

    /// The path that only brings, and a peer that goes on initiating on it. That
    /// is believed once, as an answer is, or the pair would stay split for as
    /// long as the peer tries.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_initiation_over_a_path_that_only_brings_is_not_believed() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        h.deaf.store(true, Ordering::Relaxed);
        h.one_way.store(100, Ordering::Relaxed); // the initiation is on its way
        p.a_restarts().await;
        let (_, moved) = p.follow(true).await;
        assert!(!moved && p.by_node[&p.nid].is_direct, "it initiated: stay");
        p.cooldown.clear();
        p.a_restarts().await;
        let (took, moved) = p.follow(true).await;
        assert!(moved, "its second initiation was believed too");
        assert!(took < FOLLOW_ASK_LATE, "on its packets: {took:?}");
        assert_eq!(p.kind(), Some(RelayKind::Derp));
    }

    /// A `stay` with the `/derp` probe out takes the probe down. Left behind, it
    /// would go on answering the peer there with nobody to look at it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stay_leaves_no_probe_behind() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        p.hop.as_ref().unwrap().lose.store(1, Ordering::Relaxed);
        p.stray_frame().await;
        while p.b.probe_count() == 0 {
            assert!(!p.probes.is_empty(), "settled before the probe was due");
            p.look().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (_, moved) = p.settle(false).await;
        assert!(!moved && p.by_node[&p.nid].is_direct, "it answered: stay");
        assert_eq!(p.b.probe_count(), 0, "the probe outlived the follow");
    }

    /// A `stay` older than [`FOLLOW_STAY_MEMORY`] says nothing about now: the
    /// carrier is believed again, and answers before anything goes over `/derp`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_carrier_is_believed_again_after_a_minute() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(true).await;
        let ago = Instant::now() - FOLLOW_STAY_MEMORY;
        p.by_node.get_mut(&p.nid).unwrap().follow_stayed = Some(ago);
        let (took, moved) = p.follow(false).await;
        assert!(!moved);
        assert!(took < FOLLOW_PROBE_AFTER, "one round trip, not {took:?}");
        assert_eq!(p.derp_sent.load(Ordering::Relaxed), 0, "nothing on /derp");
    }

    /// The sweep of the direct probes leaves a follow alone. This one's latch
    /// proves nothing yet, and the sweep would take it for the `/derp` stamp's
    /// proof and move the pair.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_probe_sweep_leaves_a_follow_alone() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        p.stray_frame().await;
        p.age_follow(FOLLOW_PROBE_AFTER);
        assert!(!p.look().await && p.b.probe_count() == 1);
        for _ in 0..200 {
            if p.b.probe_handshake_done(&p.pk_a) == Some(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(p.b.probe_handshake_done(&p.pk_a), Some(true));
        p.rt.sweep_upgrade_probes(
            &mut p.b,
            &mut p.by_node,
            &mut p.relay,
            &p.tun,
            &p.peers,
            &mut p.probes,
            &mut p.bq,
            SweepCause::Latch,
        )
        .await;
        assert!(p.by_node[&p.nid].is_direct, "the sweep moved the pair");
        assert!(p.probes.contains_key(&p.nid), "the sweep ended the follow");
        assert_eq!(p.b.probe_count(), 1);
    }

    /// A move leaves nothing behind that was meant for the relay it left: a
    /// request still tracked would replace `/derp` when it is granted, and so
    /// would a build in flight when it is done.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_forgets_the_relay_it_left() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_turn();
        p.a_is_on_derp();
        p.stray_frame().await;
        assert_eq!(p.b.probe_count(), 1);
        // With the probe out, the health sweep asks for a new relay.
        let cfg = peer_config_from_netmap(&p.peers[&p.nid]).unwrap();
        let relay = p.relay.as_mut().unwrap();
        relay.request(p.nid, cfg).await;
        assert!(relay.is_tracking(&p.nid));
        let build = p.bq.stamp(p.nid);
        let (_, moved) = p.settle(false).await;
        assert!(moved);
        assert!(!p.relay.as_ref().unwrap().is_tracking(&p.nid), "a request");
        assert!(!p.bq.take_if_current(&p.nid, build), "a build");
    }

    /// What one frame can make this end send, when nothing answers: four
    /// initiations on the carrier and one on `/derp` in the first 3 s.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_carrier_is_asked_four_times() {
        let mut p = Pair::new().await;
        p.hop = Some(hop(p.sock_a.local_addr().unwrap()).await);
        p.b_holds_a_on_lan(true).await;
        let h = p.hop.as_ref().unwrap();
        h.lose.store(usize::MAX, Ordering::Relaxed);
        let (inits, before) = (h.inits.clone(), h.inits.load(Ordering::Relaxed));
        p.stray_frame().await;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(3) {
            // More frames ask nothing more.
            assert!(!p.stray_frame().await && !p.look().await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(inits.load(Ordering::Relaxed) - before, 4);
        assert_eq!(p.derp_sent.load(Ordering::Relaxed), 1);
    }

    /// A subnet router whose LAN carrier is convicted while the follow is out:
    /// the conviction takes its routes along, and the pair that moves must have
    /// them again. Those the netmap approves NOW, under the rules it was given.
    async fn dies_mid_follow(revoked: bool) -> (Pair, Cidr) {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        let cidr = p.a_routes("192.168.7.0/24").await;
        p.peers.get_mut(&p.nid).unwrap().ingress_rules = Some(vec![]);
        p.b.sync_peer_ingress(&p.peers);
        p.stray_frame().await;
        if p.rt.follow_mbb {
            p.age_follow(FOLLOW_PROBE_AFTER);
            assert!(!p.look().await && p.b.probe_count() == 1);
            p.the_carrier_dies().await;
        }
        if revoked {
            p.peers.get_mut(&p.nid).unwrap().routes = vec![];
        }
        p.settle(false).await;
        assert_eq!(p.kind(), Some(RelayKind::Derp));
        assert_eq!(p.b.test_route(&IP_A), Some(p.pk_a), "its /32");
        (p, cidr)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carrier_that_dies_mid_follow_leaves_the_subnets() {
        let (p, cidr) = dies_mid_follow(false).await;
        assert_eq!(p.b.peer_subnets(&p.pk_a), [cidr], "its subnets");
        let host = Ipv4Addr::new(192, 168, 7, 20);
        assert_eq!(p.b.test_route(&host), Some(p.pk_a));
        // The ingress rules are the peer's, not the carrier's: `Some([])` still
        // reads as a denial (counted here; the test device only warns).
        for _ in 0..100 {
            p.a.send_ip_packet(&synthetic_ipv4(IP_A, IP_B, b"no")).await;
            if p.b.peer_rx_denied(&p.pk_a) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(p.b.peer_rx_denied(&p.pk_a) > 0, "the rules are gone");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_route_revoked_mid_follow_stays_gone() {
        let (p, _) = dies_mid_follow(true).await;
        assert!(p.b.peer_subnets(&p.pk_a).is_empty());
    }

    /// The exit peer's split-default is not in its netmap routes, and a move
    /// that found its carrier alive must not drop it: until the next reconcile
    /// this host's whole egress would go nowhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_exit_peer_keeps_the_default_across_a_move() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        p.a_routes("192.168.7.0/24").await;
        let held = exit_peer_allowed_ips(&p.peers[&p.nid]);
        p.b.set_peer_subnets(p.pk_a, &held);
        let (_, moved) = p.follow(true).await;
        assert!(moved);
        assert_eq!(p.b.peer_subnets(&p.pk_a), held);
    }

    /// `/derp` is down when the way out is due. The follow waits for it, and
    /// goes on when it is back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_follow_waits_out_a_relay_that_is_down() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        p.stray_frame().await;
        p.mux_b.mark_down();
        p.age_follow(Duration::from_secs(3));
        for _ in 0..5 {
            assert!(!p.look().await);
        }
        assert_eq!(p.b.probe_count(), 0, "nothing is born on a dead socket");
        assert!(p.by_node[&p.nid].is_direct, "the carrier stays");
        p.mux_b.mark_up();
        let (_, moved) = p.settle(false).await;
        assert!(moved, "the carrier's silence is known by now");
        assert_eq!(p.lan(), (1, false));
    }

    /// `/derp` goes down under the probe and stays down: nothing is proven, so
    /// nothing moves and nothing is booked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_that_dies_under_the_probe_books_nothing() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        p.stray_frame().await;
        p.mux_b.mark_down();
        // Built a moment before the socket went.
        let conn = p.mux_b.conn_for(p.pk_a);
        let dst = conn.synth_peer();
        let carrier = Carrier::relay(Arc::new(conn), dst);
        p.b.start_relay_probe(p.pk_a, IP_A, carrier, Duration::ZERO)
            .await;
        let f = p.probes.get_mut(&p.nid).unwrap().follow.as_mut();
        f.expect("a follow in flight").built = true;
        p.age_follow(Duration::from_secs(3));
        for _ in 0..10 {
            assert!(!p.look().await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        p.age_follow(STAMP_PROBE_DEADLINE);
        assert!(!p.look().await);
        assert!(p.probes.is_empty() && p.b.probe_count() == 0);
        assert!(p.by_node[&p.nid].is_direct);
        assert_eq!(p.lan(), (0, true));
    }

    /// A frame that comes while a direct probe has the slot is answered when
    /// that probe settles, and not with the peer's next frame, which may be a
    /// keepalive interval away.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_frame_during_a_direct_probe_is_not_lost() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        let dead: SocketAddr = "127.0.0.1:9".parse().unwrap();
        p.b.start_direct_probe(p.sock_b.clone(), p.pk_a, IP_A, dead, false)
            .await;
        p.probes.insert(
            p.nid,
            UpgradeProbe {
                pubkey: p.pk_a,
                overlay_ip: IP_A,
                dst: dead,
                tier: DirectTier::Public,
                since: Instant::now(),
                initiated: true,
                local: None,
                follow: None,
                beside: None,
            },
        );
        p.stray_frame().await;
        assert!(p.by_node[&p.nid].is_direct, "its verdict comes first");
        assert!(!p.look().await && p.probes[&p.nid].follow.is_none());
        assert!(follows_due(&p.probes, &p.by_node), "and the frame is owed");

        // It expires (`sweep_upgrade_probes`), and no other frame comes.
        p.probes.remove(&p.nid);
        p.b.drop_direct_probe(&p.pk_a).await;
        p.look().await;
        assert!(!p.probes.is_empty(), "the carrier is asked now");
        let (_, moved) = p.settle(false).await;
        assert!(moved);
        assert!(!follows_due(&p.probes, &p.by_node), "asked once");
    }

    /// The first look of one pair's follow can settle another's. The caller
    /// has to hear of it, or the exit routes and the view lag by a tick.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_found_on_another_pairs_frame_is_reported() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_turn();
        p.a_is_on_derp();
        p.stray_frame().await;
        for _ in 0..200 {
            if p.b.probe_handshake_done(&p.pk_a) == Some(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(p.kind(), Some(RelayKind::Turn), "latched, not looked at");

        let (kp, ip) = (WgKeypair::generate(), Ipv4Addr::new(100, 65, 9, 3));
        let (pk, other) = (kp.public.to_bytes(), ObjectId::new());
        let conn = DerpMux::new([7; 32]).0.conn_for(pk);
        let dst = conn.synth_peer();
        p.b.add_peer(pk, ip, Carrier::relay(Arc::new(conn), dst), false);
        p.b.test_latch_handshake_done(&pk);
        p.peers.insert(other, test_netmap_peer(other, ip, &kp));
        let carrier = Installed::base(pk, ip, DirectTier::Relay, old());
        p.by_node.insert(other, carrier);
        let reported = p.stray_frame_from(pk).await;
        assert_eq!(p.kind(), Some(RelayKind::Derp), "A moved");
        assert!(p.probes.contains_key(&other), "its own is in flight");
        assert!(reported);
    }

    /// A follow is about ONE carrier: replaced, it ends without a verdict.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_carrier_ends_its_follow() {
        let mut p = Pair::new().await;
        p.b_holds_a_on_lan(false).await;
        p.a_is_on_derp();
        p.stray_frame().await;
        assert!(p.by_node[&p.nid].is_direct, "moved on the frame alone");
        p.age_follow(FOLLOW_PROBE_AFTER);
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
        p.stray_frame().await;
        assert_eq!(p.kind(), Some(RelayKind::Turn), "moved on the frame alone");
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

    /// A believed carrier, asked at 0 and every 500 ms, and silent.
    fn look(since_ms: u64) -> FollowLook {
        let since = Duration::from_millis(since_ms);
        FollowLook {
            since,
            asks: true,
            believed: true,
            asked: Some((since, Duration::from_millis(since_ms % 500))),
            answered: false,
            inited: false,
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

        // The peer's own initiation says the same, before it can answer, and
        // over its packets from the floor it started on.
        for ms in [100, 650, 2_100] {
            let l = FollowLook {
                inited: true,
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

    /// Not believed again: the probe goes out at once. The carrier's answer
    /// never reads as `stay`, and it still keeps a latch from moving the pair,
    /// or two ends that both stayed would follow each other. Only its silence,
    /// or the peer's packet, moves it.
    #[test]
    fn a_carrier_that_just_answered_is_not_believed_again() {
        use FollowVerdict::*;
        let again = |ms: u64| FollowLook {
            believed: false,
            asked: ms.checked_sub(1_000).map(|ms| look(ms).asked.unwrap()),
            built: true,
            latched: true,
            ..look(ms)
        };
        let unbuilt = FollowLook {
            built: false,
            latched: false,
            ..again(0)
        };
        assert_eq!(follow_tick(&unbuilt), Build);
        // It answers.
        let answered = |ms| FollowLook {
            answered: true,
            ..again(ms)
        };
        assert_eq!(follow_tick(&answered(1_001)), Wait);
        assert_eq!(follow_tick(&answered(3_999)), Wait);
        assert_eq!(follow_tick(&answered(4_000)), Gone);
        // It is silent.
        assert_eq!(follow_tick(&again(40)), Wait);
        assert_eq!(follow_tick(&again(3_000)), Wait);
        assert_eq!(follow_tick(&again(3_001)), Moved);
        // A packet, whatever it says, and whatever the peer initiated: a path
        // that passes handshakes and drops data brings the initiation too.
        let inited = FollowLook {
            inited: true,
            ..again(1_001)
        };
        assert_eq!(follow_tick(&inited), Wait);
        for l in [again(40), answered(1_001), inited] {
            let payload = FollowLook { payload: true, ..l };
            assert_eq!(follow_tick(&payload), Moved);
        }
        // boringtun sends its second initiation at 5 s.
        assert!(FOLLOW_PACKETS_WITHIN < Duration::from_secs(5));
        assert!(FOLLOW_PACKETS_WITHIN > FOLLOW_ASK_LATE + MAJOR_POKE_DEADLINE);
    }

    /// When the question goes out: at once to a carrier that is believed, late
    /// to one that is not, then every 500 ms until it is answered or 2 s old.
    #[test]
    fn the_question_goes_out_until_it_is_answered_or_two_seconds_old() {
        let ms = Duration::from_millis;
        let first = |since_ms, believed| FollowLook {
            asked: None,
            believed,
            ..look(since_ms)
        };
        assert!(ask_now(&first(0, true)));
        assert!(!ask_now(&first(999, false)) && ask_now(&first(1_000, false)));
        let again = |first, last| FollowLook {
            asked: Some((ms(first), ms(last))),
            ..look(first)
        };
        assert!(!ask_now(&again(499, 499)) && ask_now(&again(500, 500)));
        assert!(!ask_now(&again(700, 200)) && ask_now(&again(1_999, 500)));
        assert!(!ask_now(&again(2_000, 500)), "the deadline bounds it");
        for quiet in [
            FollowLook {
                answered: true,
                ..again(500, 500)
            },
            FollowLook {
                asks: false,
                ..again(500, 500)
            },
        ] {
            assert!(!ask_now(&quiet));
        }
    }

    /// §3.4: a relay carrier is not asked; the probe goes out at once and its
    /// latch is the proof.
    #[test]
    fn a_relay_carrier_is_left_on_the_latch() {
        use FollowVerdict::*;
        let relay = |ms, built, latched| FollowLook {
            asks: false,
            believed: false,
            asked: None,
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
