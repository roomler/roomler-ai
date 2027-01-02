// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Route ownership + defense — split out of `runtime.rs` (rc.284, pure move):
//! the 2 s route-guard cadence, the peer `/32` drop helper, subnet-route
//! install, and the P5 exit-node split-default state machine (reconcile /
//! teardown / readiness). The route-war doctrine (re-assert peer `/32`s and
//! defend our own `/32` against a full-tunnel VPN) is anchored here.

use super::*;
use crate::overlay::route_pass;
use crate::start::{Again, Step};

/// The route-guard blind-tick cadence WITHOUT a live route-event
/// subscription (rc.146; sole cadence until the P4 demotion). A full-tunnel
/// VPN (Check Point) keeps re-installing a competing `/32` for each overlay
/// IP via its own NIC that swallows overlay traffic; the route table flaps
/// between it and ours. Re-asserting UNCONDITIONALLY on a tight cadence —
/// not gated on the carrier's traffic counters, because a captured route
/// means our packets never reach the WG device so `tx` stays flat and a
/// traffic-gated check would never fire — keeps the overlay winning the
/// route war. Cheap (a couple of route commands per peer) and 2 s bounds the
/// capture window to a couple of dropped pings. This cadence also RETURNS
/// mid-session if the subscription dies (see the route-event arm's `None`
/// leg), so the demoted heartbeat below never runs uncovered.
pub(super) const ROUTE_GUARD_TICK: Duration = Duration::from_secs(2);

/// P4 demotion (gated on the fleet soak: subscriptions alive 36 h+ on every
/// host, zero watch deaths, zero uncaught erasures): with a LIVE
/// route-event subscription the blind tick is belt-and-braces only — an
/// erase is re-asserted by the event arm within milliseconds (or by its
/// trailing-edge pull within `ROUTE_WAVE_MIN_INTERVAL` when it lands inside
/// a rate-limit quiet window), so the tick drops to a 30 s heartbeat.
pub(super) const ROUTE_GUARD_HEARTBEAT: Duration = Duration::from_secs(30);

/// Effective route-guard cadence. No live subscription (env-disabled,
/// platform-unavailable, or died) ⇒ [`ROUTE_GUARD_TICK`] — pre-P4 behaviour
/// exactly. With one ⇒ [`ROUTE_GUARD_HEARTBEAT`], overridable via
/// `ROOMLERD_OVERLAY_ROUTE_TICK_SECS` (2–300 s; `2` is the operator
/// revert to the old cadence; garbage/out-of-range falls back to the
/// default so a typo can never disable the guard).
pub(super) fn route_guard_cadence(watch_live: bool, env: Option<String>) -> Duration {
    if !watch_live {
        return ROUTE_GUARD_TICK;
    }
    match env.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(s) if (2..=300).contains(&s) => Duration::from_secs(s),
        _ => ROUTE_GUARD_HEARTBEAT,
    }
}

/// rc.285 — one entry of the DEFENDED SET: a prefix the overlay owns and
/// keeps re-asserting against a competing full-tunnel VPN. The set is
/// composed ONLY by [`defended_routes`] and executed ONLY by
/// [`run_defense_wave`]; every route-guard trigger (the 2 s tick, a
/// RouteWatch event) runs exactly that list, so a new defended class is
/// added in one place or not at all. Grew ad hoc before this: peer `/32`s
/// (rc.208) → own `/32` (rc.278) → own v6 `/128` + `/96` (rc.281), each
/// spliced into both select-loop arms by hand.
///
/// Deliberately NOT in the set: the P5 exit split-default `/1`s. Their
/// re-assert must stay INLINE on the select! loop — this wave runs DETACHED,
/// and a detached task with a stale snapshot could re-install a `/1` that
/// `teardown_exit_routing` (on that same loop) had just purged, black-holing
/// the host's whole egress (the self-wedge the P5 design forbids). The
/// subnet arm cannot carry them in by accident: [`installable_subnets`]
/// drops every prefix of length 0 or 1, the `/1` halves included.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Defend {
    /// An installed peer's `/32`: evict foreign competitors, then (re-)add
    /// ours at metric 1 via the overlay NIC ([`TunIo::add_peer_route`]).
    AssertPeer(Ipv4Addr),
    /// #4279 — an installed router peer's approved subnet, as
    /// [`OverlayRuntime::install_subnets`] routed it and the netmap still
    /// approves it ([`defended_subnets_of`]): put our route back via the
    /// overlay NIC when it is MISSING ([`TunIo::defend_subnet_route`]).
    /// NEVER displaces: another interface may hold the same prefix on purpose
    /// (a sibling org's adapter, the host's own LAN, a corp VPN's split
    /// include), and a guard that took it back would flip it with a sibling
    /// org's guard on every wave. Before this arm a subnet route that anything
    /// deleted stayed missing until the next carrier install for that peer ran
    /// `install_subnets` again — 35 minutes on a Windows host on 2026-11-21,
    /// with the router peer reading online throughout.
    AssertSubnet(crate::overlay::router::Cidr),
    /// Our OWN addresses — the self `/32` plus (on Windows) the derived v6
    /// `/128` and the connected ULA `/96`: EVICTION-ONLY
    /// ([`TunIo::defend_self_route`]). Re-adding our own address via the TUN
    /// risks a forwarding loop; Windows' on-link route serves local delivery
    /// the moment the competitor is gone (field-proven on winhost-a). On Linux it
    /// writes our IPv6 address again after IPv6 was off (#5371, `link_v6`).
    EvictSelf(Ipv4Addr),
    /// Change B — the block-floor maintenance step
    /// ([`TunIo::defend_block_floor`]): assert the four `plen+2` sub-prefixes
    /// of the connected overlay block (a corp VPN's `/11` out-specifics both
    /// the connected `/10` and the rc.288 metric-0 defense, so absent-`/32`
    /// traffic leaked to the CORP GATEWAY — field 2026-08-08, winhost-a), or
    /// actively retract them when the host's own uplink sits inside the block
    /// (the ISP-CGNAT self-wedge gate — decided per wave, inside the detached
    /// task, off the select loop). macOS has no floors: there the same gate
    /// decides the utun's own block route on every wave (#4117).
    BlockFloor,
}

/// P5/A1 — the subnets a peer's approval may route through the generic path:
/// every CIDR except a default route. Approving `0.0.0.0/0` on an exit node
/// fans it into every peer's netmap `routes`; installed here it would hijack
/// the whole fleet's egress with zero opt-in, so default routing toward a
/// CHOSEN exit node is a separate, opt-in path (split-default `/1`s +
/// carrier-endpoint exemptions) that never flows through this filter.
/// [`crate::overlay::router::Cidr::is_default_route`] is `prefix <= 1`, so the
/// split-default `/1` halves an exit peer's crypto-router entry carries while
/// it holds our egress are dropped too.
///
/// ONE rule for both of its users — [`OverlayRuntime::install_subnets`] (what
/// a peer install writes) and [`defended_routes`] (what every wave
/// re-asserts) — so the guard can never defend a prefix the installer
/// refused. Pure.
pub(super) fn installable_subnets(
    subnets: &[crate::overlay::router::Cidr],
) -> Vec<crate::overlay::router::Cidr> {
    subnets
        .iter()
        .copied()
        .filter(|c| !c.is_default_route())
        .collect()
}

/// #4279 — the subnets the guard defends for ONE installed peer: those
/// [`OverlayRuntime::install_subnets`] routed to it (`installed`, its
/// crypto-router entry right now) that the netmap STILL approves (`approved`,
/// the peer's `routes`), through [`installable_subnets`]. Both halves, because
/// a wave is made of what the loop held when it was armed, and the entry follows
/// the netmap in a step of its own ([`OverlayRuntime::follow_subnets`]):
///
/// - approved but not yet installed: no crypto-router entry, so an OS route
///   would pull the range into the TUN and drop it there. Not defended.
/// - installed but no longer approved: the guard must not keep a revoked
///   route alive. Not defended; the entry's own step deletes it.
///
/// Pure.
pub(super) fn defended_subnets_of(
    installed: &[crate::overlay::router::Cidr],
    approved: &[String],
) -> Vec<crate::overlay::router::Cidr> {
    let approved: Vec<crate::overlay::router::Cidr> = approved
        .iter()
        .filter_map(|r| crate::overlay::router::Cidr::parse(r))
        .collect();
    installable_subnets(installed)
        .into_iter()
        .filter(|c| approved.contains(c))
        .collect()
}

/// Compose the defended set from the live peer table + our own address.
/// Peers first, then their subnets, self next, the block floor LAST — the
/// peer/self shape the arms have used since rc.278, locked by
/// `route_reassert_covers_self_and_peers`. The floor entry is unconditional
/// here: its per-wave assert-vs-retract decision (the ISP-CGNAT gate) lives
/// in [`TunIo::defend_block_floor`] so it runs inside the DETACHED wave, not
/// on the select loop.
///
/// #4279 — each installed peer's subnets come from [`defended_subnets_of`]:
/// `installed_subnets` answers what the crypto-router holds for a public key
/// (`WgDevice::peer_subnets`, read on the select loop), and `current_peers`
/// is the netmap the loop holds. Each CIDR is listed once, however many
/// routers claim it (one OS route serves them all; the crypto-router's
/// tie-break picks the carrier).
pub(super) fn defended_routes(
    by_node: &HashMap<ObjectId, Installed>,
    current_peers: &HashMap<ObjectId, NetmapPeer>,
    self_v4: Ipv4Addr,
    installed_subnets: impl Fn(&[u8; 32]) -> Vec<crate::overlay::router::Cidr>,
) -> Vec<Defend> {
    let mut set: Vec<Defend> = by_node
        .values()
        .map(|e| Defend::AssertPeer(e.overlay_ip))
        .collect();
    let mut subnets: Vec<crate::overlay::router::Cidr> = Vec::new();
    for (id, e) in by_node {
        let approved = current_peers
            .get(id)
            .map(|np| np.routes.as_slice())
            .unwrap_or_default();
        for c in defended_subnets_of(&installed_subnets(&e.pubkey), approved) {
            if !subnets.contains(&c) {
                subnets.push(c);
            }
        }
    }
    set.extend(subnets.into_iter().map(Defend::AssertSubnet));
    set.extend([Defend::EvictSelf(self_v4), Defend::BlockFloor]);
    set
}

/// #4279 — the subnet arm's default: ON. [`subnet_guard_enabled`] reads it
/// unless the environment says otherwise, and the switch's cell runs a wave
/// with it, so a default flipped to off fails that cell.
pub(super) const SUBNET_GUARD_DEFAULT: bool = true;

/// #4279 — `ROOMLERD_OVERLAY_SUBNET_GUARD=0` stops the route guard from
/// putting a router peer's subnet routes back ([`Defend::AssertSubnet`]): a
/// subnet route that goes missing then stays missing until the router peer's
/// next carrier install, as before #4279. Every other arm is unchanged. For a
/// host that deletes our route on purpose, such as a Linux host whose own LAN
/// is the advertised subnet and that wants the LAN's route back. Read on
/// every wave, from the daemon's environment.
fn subnet_guard_enabled() -> bool {
    crate::env::flag("OVERLAY_SUBNET_GUARD", SUBNET_GUARD_DEFAULT)
}

/// #4279 — the switch's INFO is said once per process, by the first wave that
/// carries a subnet while the switch is off.
static SUBNET_GUARD_OFF_SAID: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Execute one defense wave — the ONLY consumer of [`defended_routes`].
/// Runs detached from the select! loop, as the adapter's one
/// [pass](route_pass) (rc.206: a slow Windows route batch must never stack
/// concurrent delete-then-add on the same prefix, and awaiting it inline would
/// stall the outbound TUN arm). It ends with its overlay (#3471): the step it
/// is in is the last one.
pub(super) async fn run_defense_wave(tun: Arc<dyn TunIo>, set: Vec<Defend>) {
    run_defense_wave_with(tun, set, subnet_guard_enabled(), &SUBNET_GUARD_OFF_SAID).await;
}

/// [`run_defense_wave`] with the subnet switch passed in
/// ([`subnet_guard_enabled`]), so a cell sets it without touching the process
/// environment, which the cells share while they run in parallel. The flag
/// that says the switch's INFO once ([`SUBNET_GUARD_OFF_SAID`]) is passed in
/// too, so a cell reads that line whatever the cells before it said.
pub(super) async fn run_defense_wave_with(
    tun: Arc<dyn TunIo>,
    set: Vec<Defend>,
    subnet_guard: bool,
    off_said: &std::sync::atomic::AtomicBool,
) {
    // FR-68 — the wave is the unit of work a route war multiplies: every
    // eviction is a FIB change, which feeds our own route-change subscription,
    // which arms the next wave. Waves/min far above the 30 s heartbeat means
    // the guard is driving itself rather than reacting to the network.
    crate::evidence::ROUTE_WAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // v3 (#23) — the peer list doubles as the reclaim step's target set.
    let peers: Vec<Ipv4Addr> = set
        .iter()
        .filter_map(|e| match e {
            Defend::AssertPeer(ip) => Some(*ip),
            _ => None,
        })
        .collect();
    for entry in set {
        let step = match entry {
            Defend::AssertPeer(_) => "a peer's route",
            Defend::AssertSubnet(_) => "a subnet's route",
            Defend::EvictSelf(_) => "our own address",
            Defend::BlockFloor => "the block floor",
        };
        if !route_pass::goes_on(step) {
            return;
        }
        match entry {
            Defend::AssertPeer(ip) => {
                tun.add_peer_route(ip).await.ok();
            }
            Defend::AssertSubnet(cidr) => {
                if subnet_guard {
                    tun.defend_subnet_route(&cidr.to_string()).await.ok();
                } else if !off_said.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    // #4380 — on the route guard's own target, which the
                    // daemon keeps at INFO under every `RUST_LOG`.
                    info!(
                        target: crate::overlay::ROUTE_GUARD_LOG,
                        %cidr,
                        "overlay: the route guard leaves subnet routes alone on this host \
                         (ROOMLERD_OVERLAY_SUBNET_GUARD is off): a router peer's subnet route \
                         that goes missing stays missing until that peer's next carrier install"
                    );
                }
            }
            Defend::EvictSelf(ip) => tun.defend_self_route(ip).await,
            Defend::BlockFloor => tun.defend_block_floor().await,
        }
    }
    // v3 (#23) — the ownership CHECK runs last, against the freshest
    // possible table: with the interface metric pinned to 0 our rows win
    // every tie outright, so this only has work to do when the pin was
    // reverted (adapter reset / profile change) or a third product outranks
    // us — both of which it reports rather than fights.
    if !peers.is_empty() && route_pass::goes_on("who wins each peer") {
        tun.verify_peer_path_ownership(&peers).await;
    }
}

/// Whether a teardown should also drop the peer's OS `/32`. `Keep` is for a
/// RE-INSTALL of the SAME node (a WG key rotation): the route is about to be
/// re-added for the same address, so dropping it only flaps the host route —
/// and on Windows every add/del is a slow IP-Helper round-trip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PeerRoute {
    Drop,
    Keep,
}

/// Drop a peer's OS `/32` — UNLESS the address is still claimed by ANOTHER
/// installed peer.
///
/// Overlay addresses are RECYCLED: the server returns a removed device's host
/// number to the tenant's pool, so by the time we reap a stale peer its address
/// may already belong to a live one. Deleting the route unconditionally would
/// blackhole the new owner with nothing to re-install it (`install_peers` skips
/// a node that is already in `by_node`).
///
/// Call AFTER the removed peer is out of `by_node`, so the scan sees only
/// survivors.
pub(super) async fn del_peer_route_if_unowned(
    tun: &Arc<dyn TunIo>,
    by_node: &HashMap<ObjectId, Installed>,
    ip: Ipv4Addr,
) {
    if by_node.values().any(|e| e.overlay_ip == ip) {
        debug!(%ip, "overlay: keeping the OS route — the address was recycled to a live peer");
        return;
    }
    tun.del_peer_route(ip).await;
}

/// P5 exit-node — the two IPv4 split-default halves. Installing these (as OS
/// routes via the overlay NIC + as the exit peer's WG `allowed_ips`) beats the
/// host's `0.0.0.0/0` default by longest-prefix WITHOUT deleting it, so the OS
/// default self-heals the instant the overlay routes go away (a crash / kill
/// can't strand the host offline — see A2/D3 in the P5 plan). `pub(crate)` so the
/// crash-safety purge ([`crate::overlay::tun::purge_split_default`]) removes EXACTLY what
/// the installer installs — one source of truth, symmetric by construction.
pub(crate) const SPLIT_DEFAULT_V4: [&str; 2] = ["0.0.0.0/1", "128.0.0.0/1"];
/// P5 exit-node — the two IPv6 halves, installed via the overlay NIC as a
/// FAIL-CLOSED measure: the crypto-router drops any non-derived-ULA v6
/// destination, so routing `::/1` + `8000::/1` into the overlay blackholes ALL
/// v6 internet egress. Without this a dual-stack host would send v4 through the
/// exit but leak v6 straight out its uplink (silent AAAA deanonymisation). Full
/// v6 exit egress is a follow-up (S3b); this is the minimum-safe stance (A5).
pub(crate) const SPLIT_DEFAULT_V6: [&str; 2] = ["::/1", "8000::/1"];

/// P5 — resolve the operator's chosen exit-node selector (a [`NetmapPeer`]'s
/// `name` or a node-id hex string) to a concrete node in the current netmap.
/// Pure, so the name-vs-hex match is unit-tested directly. `None` when no peer
/// matches (the chosen exit isn't in the mesh yet — reconcile defers rather than
/// blackholing egress waiting for it).
pub(super) fn resolve_exit_peer(
    selector: &str,
    peers: &HashMap<ObjectId, NetmapPeer>,
) -> Option<ObjectId> {
    let selector = selector.trim();
    peers
        .values()
        .find(|np| np.name == selector || np.node_id.to_hex() == selector)
        .map(|np| np.node_id)
}

/// P5 — did a NAME selector drift to a DIFFERENT machine than the one it first
/// resolved to?
///
/// A name is not a stable identity: removing a device releases its MagicDNS name
/// back to the network, so the same label can later belong to another machine.
/// Following it would silently redirect this host's ENTIRE internet egress. Once
/// we have captured the default route through a named peer we refuse to follow
/// the label elsewhere without operator action; a node-id hex selector is
/// unambiguous by construction and never drifts. Pure.
pub(super) fn exit_selector_drifted(
    pinned: Option<ObjectId>,
    selector: &str,
    resolved: ObjectId,
) -> bool {
    selector.trim() != resolved.to_hex() && pinned.is_some_and(|p| p != resolved)
}

/// P5 — is `peer` an admin-APPROVED exit node? The client only routes its
/// default egress through a peer whose netmap `routes` carry a default route
/// (`0.0.0.0/0`); the server only ever puts one there via the dedicated
/// exit-node approval (A6), so this is the client-side half of the admin gate —
/// naming a peer that wasn't approved as an exit node stays inert. Pure.
pub(super) fn peer_is_approved_exit(peer: &NetmapPeer) -> bool {
    peer.routes
        .iter()
        .filter_map(|r| crate::overlay::router::Cidr::parse(r))
        .any(|c| c.is_default_route())
}

/// P5 — the carrier-critical endpoint IPs that MUST bypass the split-default
/// (pinned via the ORIGINAL gateway) for the mesh to survive exit routing: the
/// coordination server's resolved IPs, every live RELAY carrier's coturn worker
/// IPs (both our own allocation `relay_local` and the peer's `relay_dst`), AND
/// (Phase A) every PUBLIC-DIRECT carrier's peer address. A SAME-LAN direct
/// carrier is on-link (a connected route more specific than a `/1`), so it needs
/// no exemption — but a public-direct carrier crosses the internet via the
/// default route, so without pinning its dst the split-default would swallow the
/// path to the exit itself and self-wedge. Pure, so the set arithmetic is
/// unit-tested against synthetic carriers.
pub(super) fn exit_exemption_set(
    server_ips: &[IpAddr],
    by_node: &HashMap<ObjectId, Installed>,
) -> HashSet<IpAddr> {
    let mut set: HashSet<IpAddr> = server_ips.iter().copied().collect();
    for inst in by_node.values() {
        if let Some(a) = inst.relay_local {
            set.insert(a.ip());
        }
        if let Some(a) = inst.relay_dst {
            set.insert(a.ip());
        }
        if let Some(a) = inst.public_direct_dst {
            set.insert(a.ip());
        }
        // #5312 — and those of the relay link that is tried beside a `/derp` one.
        if let Some((own, dst)) = inst.trying {
            set.extend(own.map(|a| a.ip()));
            set.insert(dst.ip());
        }
    }
    // P7 — a DERP carrier's `relay_parts` hold SYNTHETIC `127.x.y.z`
    // placeholder addresses (pubkey-derived, non-routable); they must never
    // become exemption routes via the physical gateway. DERP's real transport
    // is the server WS, whose IPs are already in `server_ips`.
    set.retain(|ip| !ip.is_loopback());
    set
}

/// Is an address that this STUN server saw the exit's, and not ours? One that is pinned
/// around the exit ([`exit_exemption_set`]) sees ours, and says nothing new when the exit
/// goes off.
pub(super) fn seen_through_exit(exit: &ExitRoutingState, stun: Option<SocketAddr>) -> bool {
    let around = stun.is_some_and(|server| exit.exemptions.contains(&server.ip()));
    exit.split_default_installed && !around
}

/// P5 — the exit peer's WG `allowed_ips` while it carries this node's default
/// egress: its own real (non-default) advertised subnets UNIONed with the two
/// v4 split-default halves, so packets to any non-overlay v4 destination
/// encapsulate to it (the `/1`s) while its `/32` host route + any real subnets
/// keep winning by longest-prefix for their own ranges. A peer that advertised
/// only `0.0.0.0/0` yields exactly the two `/1`s. Pure.
pub(super) fn exit_peer_allowed_ips(exit: &NetmapPeer) -> Vec<crate::overlay::router::Cidr> {
    let mut cidrs: Vec<crate::overlay::router::Cidr> = peer_config_from_netmap(exit)
        .map(|c| c.subnets)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| !c.is_default_route())
        .collect();
    // unwrap: both are valid /1 CIDR literals (const-correct, covered by tests).
    cidrs.push(crate::overlay::router::Cidr::parse(SPLIT_DEFAULT_V4[0]).unwrap());
    cidrs.push(crate::overlay::router::Cidr::parse(SPLIT_DEFAULT_V4[1]).unwrap());
    cidrs
}

/// FR-97 — does a peer's current allowed-IPs set lack either v4
/// split-default half? Pure.
pub(super) fn split_default_missing(current: &[crate::overlay::router::Cidr]) -> bool {
    SPLIT_DEFAULT_V4.iter().any(|half| {
        // unwrap: both are valid /1 CIDR literals (const-correct, covered by tests).
        let half = crate::overlay::router::Cidr::parse(half).unwrap();
        !current.contains(&half)
    })
}

/// #3562 — what a client says while its exit serves IPv4 only.
pub(super) const EXIT_SERVES_V4_ONLY: &str = "the exit serves IPv4 only";
/// S3b — what a client says while it cannot pin every v6 address of its
/// coordination server (no v6 uplink to exempt it through).
pub(super) const NO_V6_EXEMPTION: &str = "no v6 uplink to exempt the coordination server";

/// #3562 — whether global IPv6 routes through the exit: the exit's statement
/// × whether this client pinned every v6 exemption. An exit that says nothing
/// (`None`) is from before #3562 and keeps today's rule. Its "no" wins over a
/// missing pin: it is the stable reason, the one an operator can act on.
pub(super) fn v6_egress(exit_serves_v6: Option<bool>, v6_pinned: bool) -> Result<(), &'static str> {
    if exit_serves_v6 == Some(false) {
        return Err(EXIT_SERVES_V4_ONLY);
    }
    if !v6_pinned {
        return Err(NO_V6_EXEMPTION);
    }
    Ok(())
}

/// P5 — is the chosen exit peer ready to carry this node's default egress?
/// `Ok((id, np, pubkey))` when it is present in the netmap, admin-APPROVED
/// (`peer_is_approved_exit`), AND has a live carrier; else `Err(reason)` — the
/// operator-facing split-tunnel reason surfaced in [`ExitNodeStatus`] (S4). Pure,
/// so the reason mapping is unit-tested directly.
pub(super) fn exit_readiness(
    selector: &str,
    current_peers: &HashMap<ObjectId, NetmapPeer>,
    by_node: &HashMap<ObjectId, Installed>,
) -> Result<(ObjectId, NetmapPeer, [u8; 32]), &'static str> {
    let id = resolve_exit_peer(selector, current_peers)
        .ok_or("exit node not visible in the mesh yet")?;
    let np = current_peers
        .get(&id)
        .ok_or("exit node not visible in the mesh yet")?;
    if !peer_is_approved_exit(np) {
        return Err("not an admin-approved exit node (no 0.0.0.0/0 approved)");
    }
    let inst = by_node
        .get(&id)
        .ok_or("exit node has no live carrier yet")?;
    Ok((id, np.clone(), inst.pubkey))
}

/// P5 — the LocalAPI [`ExitNodeStatus`] for the daemon view (S4), or `None` when
/// this node isn't an exit-node client. `active` mirrors the installed
/// split-default; `withheld_reason` is surfaced only while inactive (a stale
/// reason left on the state is suppressed once routing is active). Pure.
pub(super) fn exit_node_status(
    selector: Option<&str>,
    state: &ExitRoutingState,
) -> Option<ExitNodeStatus> {
    let selector = selector?.to_string();
    Some(ExitNodeStatus {
        selector,
        active: state.split_default_installed,
        withheld_reason: if state.split_default_installed {
            None
        } else {
            state.withheld_reason.clone()
        },
        // S3b — global IPv6 also routes through the exit only when v4 is active
        // AND v6 egress was enabled (v6 exemptions pinned). Otherwise v6 is
        // fail-closed even while v4 egress is active.
        // FR-97 P0c-3 — and never from a netstack node: its SOCKS5 front
        // refuses every IPv6 destination that is not an overlay address, so
        // no global v6 packet leaves it for the exit, whatever the router holds.
        v6_active: state.split_default_installed
            && state.v6_active == Some(true)
            && state.socks5_port.is_none(),
        // #3562 — and why IPv6 is fail-closed, while IPv4 routes through the
        // exit. Never from a netstack node: it carries no global IPv6 at all,
        // and its status already says so.
        v6_withheld_reason: if state.split_default_installed
            && state.v6_active != Some(true)
            && state.socks5_port.is_none()
        {
            state.v6_withheld_reason.map(str::to_string)
        } else {
            None
        },
        // S4b — DNS steered through the exit only while v4 egress is active. A steer
        // that outlives it is said on its own.
        dns_steered: state.split_default_installed && state.dns_steered,
        dns_steer_stays: !state.split_default_installed && state.dns_steered,
        socks5_port: state.socks5_port,
    })
}

/// S4b — whether the exit's DNS steer may run now: only beside an installed
/// split-default, once, and with MagicDNS on only at a live local resolver.
///
/// FR-97 P0c-3 — never from a netstack node. Its OS routes nothing through the
/// exit, so a steer would only move every app on the host to the public
/// upstream over the uplink: the Windows NRPT rule and the macOS resolver entry
/// are host-wide, and on a managed laptop they would cut off its internal
/// names. Only the SOCKS5 front's dials use the exit. Pure, so the gate is
/// tested on every OS.
pub(super) fn dns_steer_allowed(state: &ExitRoutingState) -> bool {
    state.split_default_installed
        && !state.dns_steered
        && state.socks5_port.is_none()
        && (state.dns_magic_domain.is_none() || state.dns_bound)
        && state.dns_target.is_some()
}

/// S4 — record the split-tunnel WITHHELD reason on the state and log it ONCE per
/// reason change (dedup on `state.withheld_reason`), so a persistently-withheld
/// exit config doesn't spam the log every reconcile while still surfacing each
/// distinct cause. The live reason is also exposed via [`ExitNodeStatus`] for
/// `roomler status`.
pub(super) fn note_withheld(state: &mut ExitRoutingState, selector: &str, reason: &str) {
    if state.withheld_reason.as_deref() != Some(reason) {
        warn!(
            exit = %selector, reason,
            "overlay exit-node: default routing WITHHELD (split-tunnel safety) — egress stays on the local uplink"
        );
        state.withheld_reason = Some(reason.to_string());
    }
}

/// FR-97 P1a — how often, at most, the pinned exemptions are re-checked
/// against the uplink ([`TunIo::stale_host_exemptions`]). The sweep reconciles
/// every few seconds and every carrier event reconciles too; a re-check costs
/// a table read per family (a `netstat` on macOS, an `ip route show` on Linux,
/// an in-memory FIB snapshot on Windows), so a burst of carrier events at
/// startup must not multiply it. A moved uplink is still noticed within a
/// sweep.
pub(super) const EXEMPTION_RECHECK_EVERY: Duration = Duration::from_secs(3);

/// FR-97 P1a — is a re-check of the pinned exemptions due? Pure.
pub(super) fn exemption_recheck_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= EXEMPTION_RECHECK_EVERY)
}

/// FR-171 — how long an address of the coordination server stays exempt after it was last
/// named by a lookup, and a connection last stood on it. Six times the life of an answer
/// (`ctl_dns::TTL`): a name server can give another part of a longer list each time, and
/// routes do not come and go with that. A dial, which goes to what was known when it
/// began, is over in a minute.
pub(super) const SERVER_ADDRESS_KEPT: Duration = Duration::from_secs(30 * 60);
/// FR-171 — no more of its addresses than this are exempt, whatever a name server says;
/// which ones, [`ExitRoutingState::servers_by_rank`] says. Only what a connection stands
/// on is exempt in every case.
pub(super) const SERVER_ADDRESSES: usize = 16;

/// FR-171 — what is known of one of the coordination server's addresses.
#[derive(Debug, Clone, Copy)]
pub(super) struct ServerAddress {
    /// When a lookup named it, or a connection stood on it, for the last time.
    last: tokio::time::Instant,
    /// That is [`SERVER_ADDRESS_KEPT`] ago or longer.
    old: bool,
    /// Its place in the answer that names it. `None`: no answer names it any more.
    place: Option<usize>,
    /// A connection stands on it.
    in_use: bool,
}

/// FR-171 — is `ip` the same machine wherever it is asked for? An address of a private
/// network, or of the mesh, is not: from a lookup that went through the exit it means one
/// on the exit's side, and a pin would send this host's traffic for it to the uplink.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => direct::is_public_v4(v4),
        IpAddr::V6(v6) => v6.segments()[0] & 0xe000 == 0x2000,
    }
}

/// FR-97 P1a — record that pinning `ip` failed with `err`. `true` when that
/// is news worth a WARN: the first failure for `ip`, or a different cause.
/// The gate retries on every reconcile, which is every few seconds, and the
/// field Mac on 0.4.132 logged the same failure every ~5 s for as long as it
/// was up.
pub(super) fn note_exemption_failure(state: &mut ExitRoutingState, ip: IpAddr, err: &str) -> bool {
    if state.exemption_failures.get(&ip).map(String::as_str) == Some(err) {
        return false;
    }
    state.exemption_failures.insert(ip, err.to_string());
    true
}

/// FR-97 P1a — the withheld reason when a v4 exemption cannot be pinned: the
/// device's own cause for the lowest such address. Lowest, so the reason (the
/// withhold WARN's dedup key, and what `roomler status` prints) is the same on
/// every reconcile rather than following a hash set's order. Pure.
pub(super) fn exemption_withheld_reason(
    want: &HashSet<IpAddr>,
    state: &ExitRoutingState,
) -> String {
    let lowest = want
        .iter()
        .filter(|ip| ip.is_ipv4() && !state.exemptions.contains(ip))
        .min();
    match lowest {
        Some(ip) => match state.exemption_failures.get(ip) {
            Some(err) => format!("carrier-endpoint exemption for {ip} unavailable: {err}"),
            None => format!("carrier-endpoint exemption for {ip} unavailable"),
        },
        None => "carrier-endpoint exemption unavailable".to_string(),
    }
}

/// P5 exit-node — live state of default-route capture, owned by [`run`]'s loop.
#[derive(Default)]
pub(super) struct ExitRoutingState {
    /// The exit peer currently carrying our egress, once chosen + reachable +
    /// carriered + approved. `None` when inactive.
    pub(super) active_peer: Option<ObjectId>,
    /// `/32` (host) exemptions currently pinned via the original gateway — so we
    /// add only NEW ones per reconcile and revert exactly on teardown.
    pub(super) exemptions: HashSet<IpAddr>,
    /// FR-97 P1a — the cause last logged per endpoint that would not pin, so
    /// the WARN fires once per cause ([`note_exemption_failure`]) and the
    /// withheld reason can name it. Cleared for an endpoint when it pins;
    /// pruned to the endpoints still wanted.
    pub(super) exemption_failures: HashMap<IpAddr, String>,
    /// FR-97 P1a — when the pins were last re-checked against the uplink; see
    /// [`EXEMPTION_RECHECK_EVERY`].
    pub(super) exemptions_checked_at: Option<Instant>,
    /// FR-171 — the coordination server's addresses, those that were named or in use in
    /// the last while and those that are still pinned.
    pub(super) servers: HashMap<IpAddr, ServerAddress>,
    /// FR-171 — how many of them the log has said that [`SERVER_ADDRESSES`] leaves out.
    pub(super) servers_left_out: usize,
    /// FR-171 — held while the default route is the exit's, and so are the answers to
    /// this host's lookups.
    pub(super) through_exit: Option<crate::ctl_dns::ThroughExit>,
    /// Whether the v4 split-default (`0.0.0.0/1`+`128.0.0.0/1`) is installed.
    pub(super) split_default_installed: bool,
    /// S4 — why default routing is currently WITHHELD (the split-tunnel signal),
    /// surfaced in [`ExitNodeStatus`]. `None` when active or not configured. Also
    /// the dedup key for the withhold WARN (log only on a reason change).
    pub(super) withheld_reason: Option<String>,
    /// S3b — global IPv6 egress state: `None` = undecided; `Some(true)` = v6
    /// routes through the exit; `Some(false)` = v6 fail-closed (no v6 uplink to
    /// exempt the coordination server, or a Windows exit). Reset to `None` on
    /// teardown. Independent of `split_default_installed` (v4) per BLOCKER-1 — v6
    /// never gates v4. Also the transition-log dedup key.
    pub(super) v6_active: Option<bool>,
    /// #3562 — why v6 is fail-closed ([`v6_egress`]'s answer), for
    /// `roomler status`. With `v6_active`, the transition-log dedup key; reset
    /// with it on teardown.
    pub(super) v6_withheld_reason: Option<&'static str>,
    /// S4b — exit-node DNS steering context + state. `dns_magic_domain`: `Some` =
    /// MagicDNS on (steer "." at the local resolver, `dns_target` on self_v4, which
    /// forwards to the network upstream via the exit); `None` = MagicDNS off (steer
    /// "." at `dns_target` == the public upstream directly). `dns_bound`: the local
    /// resolver bound (only gates the MagicDNS-on steer — steering at a dead
    /// resolver would blackhole ALL DNS). `dns_steered`: the "." catch-all steer is
    /// currently installed. It is set beside `split_default_installed` alone, and
    /// outlives that where it could not be taken out yet.
    pub(super) dns_magic_domain: Option<String>,
    pub(super) dns_target: Option<std::net::SocketAddrV4>,
    pub(super) dns_bound: bool,
    pub(super) dns_steered: bool,
    /// A steer that is not in may have left a part of it: on Linux it is two programs.
    pub(super) dns_part: bool,
    /// #5363 — the steer is looked after for as long as this is there: never beyond the
    /// runtime that asked for it (Linux).
    pub(super) dns_runtime: Arc<()>,
    /// When a change of that steer that was not started is tried again.
    pub(super) dns_again: Again,
    /// The node a NAME selector first resolved to, this process lifetime.
    /// Overlay names are RELEASED when a device is removed and can be taken by a
    /// different machine, so once we have routed our whole egress through one we
    /// refuse to follow the same label elsewhere — see
    /// [`exit_selector_drifted`]. `None` for a hex selector (unambiguous) or
    /// before the first successful resolution.
    pub(super) pinned_exit: Option<ObjectId>,
    /// FR-97 P0c-3 — the netstack SOCKS5 front's port, when that is this
    /// node's device. Fixed for the runtime's life: a netstack node installs
    /// no OS routes, so the split-default lives only in the userspace router
    /// and the exit carries only what the front dials. Reported in
    /// [`ExitNodeStatus::socks5_port`].
    pub(super) socks5_port: Option<u16>,
}

/// Surface a duplicate subnet claim — NEVER silently. Two live routers approved
/// for the same CIDR is an admin error the data plane can only expose: the
/// crypto-router keeps both claims and tie-breaks deterministically (higher
/// pubkey wins), so the losing claimant's replies are RPF-denied — the field
/// 2026-08-25 signature (`rx_denied` climbing on the honest router while corp
/// egress looped through a claimant with no working uplink). The server refuses
/// NEW duplicate approvals; this catches rows that pre-date the guard.
pub(super) fn warn_subnet_conflicts(
    node_id: ObjectId,
    conflicts: &[(crate::overlay::router::Cidr, [u8; 32])],
) {
    for (cidr, other) in conflicts {
        warn!(
            peer = %node_id,
            %cidr,
            other_claimant = %crate::overlay::wg::short_key(other),
            "overlay: TWO subnet routers claim this CIDR — the deterministic \
             tie-break picks one carrier and the loser's replies RPF-deny; \
             revoke the stale approval (one live router per CIDR)"
        );
    }
}

impl ExitRoutingState {
    /// The exit's DNS steer, or a part of one, is to be taken out as the exit goes.
    fn dns_is_to_go(&self) -> bool {
        self.dns_steered || self.dns_part
    }

    /// FR-171 — brings [`servers`](Self::servers) up to date with what is known of
    /// `names`. `first` is what it starts with.
    fn follow_servers(&mut self, first: &[IpAddr], names: &[String]) {
        let now = tokio::time::Instant::now();
        let new = |place| ServerAddress {
            last: now,
            old: false,
            place,
            in_use: false,
        };
        if self.servers.is_empty() {
            for (place, ip) in first.iter().enumerate() {
                let server = self.servers.entry(ip.to_canonical());
                server.or_insert(new(Some(place)));
            }
        }
        let mut named = Vec::new();
        for name in names {
            let known = crate::ctl_dns::addresses(name);
            named.extend(
                known
                    .ips
                    .into_iter()
                    .filter(|ip| !ip.is_unspecified() && (is_public(*ip) || !known.through_exit)),
            );
        }
        // Nothing is known that could take the place of what is here.
        let all_stay = named.is_empty();
        if !all_stay {
            self.servers.values_mut().for_each(|s| s.place = None);
        }
        for (place, ip) in named.into_iter().enumerate() {
            let server = self.servers.entry(ip).or_insert(new(None));
            server.last = now;
            server.place.get_or_insert(place);
        }
        for (ip, server) in &mut self.servers {
            server.in_use = crate::ctl_dns::in_use(*ip);
            if all_stay || server.in_use {
                server.last = now;
            }
            server.old = now.duration_since(server.last) >= SERVER_ADDRESS_KEPT;
        }
        let pinned = &self.exemptions;
        self.servers.retain(|ip, s| !s.old || pinned.contains(ip));
    }

    /// FR-171 — the server's addresses, and those come first that are to be exempt before
    /// others: what a connection stands on; what is pinned and still named; new ones, in
    /// the order of the answer; what is not named any more, the youngest first. So a long
    /// answer that comes in another order each time moves no route.
    fn servers_by_rank(&self) -> Vec<(IpAddr, ServerAddress)> {
        let mut ranked: Vec<_> = self.servers.iter().map(|(ip, s)| (*ip, *s)).collect();
        ranked.sort_by_key(|(ip, s)| {
            let pinned = self.exemptions.contains(ip);
            let youngest = std::cmp::Reverse(s.last);
            let not_named = s.place.is_none();
            (!s.in_use, not_named, youngest, !pinned, s.place, *ip)
        });
        ranked
    }
}

#[cfg(test)]
tokio::task_local! {
    /// A test's stand-in for a DNS change that waits: it hears the target, no
    /// program of the OS runs, and the change never ends.
    pub(super) static HELD_STEER: mpsc::UnboundedSender<std::net::SocketAddrV4>;
}

/// The exit's DNS change. It runs programs of the OS, so it can take minutes on a
/// busy host. Beside one of the start before (#3291) it is not started.
async fn steer_dns(target: std::net::SocketAddrV4, state: &ExitRoutingState) -> Step {
    #[cfg(test)]
    if let Ok(held) = HELD_STEER.try_with(Clone::clone) {
        let _ = held.send(target);
        return std::future::pending().await;
    }
    dns::steer_default_dns(
        target,
        state.dns_magic_domain.as_deref(),
        &state.dns_runtime,
    )
    .await
}

/// Take the exit's DNS steer out. Where that was not started the steer is still
/// there, so `dns_steered` stays, and [`OverlayRuntime::withdraw_exit_routing`] tries
/// it again.
async fn unsteer_dns(state: &mut ExitRoutingState) {
    let out = dns::unsteer_default_dns().await;
    if out.is_due() {
        if note_dns_is_due(state, out) {
            warn!("overlay exit-node: the DNS steer is still to be taken out; this is tried again");
        }
    } else {
        (state.dns_steered, state.dns_part) = (false, false);
        if state.dns_again.over() {
            info!("overlay exit-node: the DNS steer is taken out now");
        }
    }
}

/// A change of the steer is still to be made. Beside a purge it has no time to wait:
/// the loop hears the purge's end. Returns whether that is to be said.
fn note_dns_is_due(state: &mut ExitRoutingState, step: Step) -> bool {
    if !dns::changes_wait() {
        let waits = step.dns_waits();
        state.dns_again.not_started(Instant::now(), waits);
    }
    state.dns_again.first()
}

/// How long the select loop stands still at most, for the wave under way and then for
/// the routes it takes out ([`OverlayRuntime::follow_subnets`]). Neither a wave nor a
/// program that it or a removal runs has an end of its own.
pub(super) const LOOP_WAITS: Duration = Duration::from_secs(5);

/// This overlay's wave that is out, for the loop that takes a route away behind it. That
/// there is one at a time is the adapter's ([`route_pass`]).
#[derive(Default)]
pub(super) struct Waves {
    one: Arc<tokio::sync::Mutex<()>>,
    /// The loop has waited for the wave under way once, and it did not end.
    overdue: std::sync::atomic::AtomicBool,
}

impl Waves {
    /// `wave`, which is under way until it ends.
    pub(super) fn holds<W>(&self, wave: W) -> impl Future<Output = ()> + Send + use<W>
    where
        W: Future<Output = ()> + Send,
    {
        let under_way = self.try_start();
        async move {
            let _under_way = under_way;
            wave.await
        }
    }

    /// What a new wave holds while it runs. `None` while one is under way.
    pub(super) fn try_start(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let free = self.one.clone().try_lock_owned().ok()?;
        self.overdue
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Some(free)
    }

    /// Waits until no wave is under way, for [`LOOP_WAITS`] at most, and never twice for
    /// the same one: `None` is a wave that has not ended.
    async fn ended(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(free) = self.try_start() {
            return Some(free);
        }
        if self.overdue.load(Relaxed) {
            return None;
        }
        let free = tokio::time::timeout(LOOP_WAITS, self.one.clone().lock_owned()).await;
        if free.is_err() {
            self.overdue.store(true, Relaxed);
            warn!(
                waited = ?LOOP_WAITS,
                "overlay: the route guard's wave does not end; subnet routes are taken out \
                 beside it"
            );
        }
        free.ok()
    }
}

/// Take these subnet routes out of the OS, one after the other. One whose removal does
/// not end is left to itself, and the others still go.
async fn take_out(tun: Arc<dyn TunIo>, gone: Vec<crate::overlay::router::Cidr>) {
    for cidr in gone {
        let route = cidr.to_string();
        let out = tokio::time::timeout(LOOP_WAITS, tun.del_cidr_route(&route));
        if out.await.is_ok() {
            info!(%cidr, "overlay: no route of ours for this subnet now");
        } else {
            warn!(%cidr, waited = ?LOOP_WAITS, "overlay: the removal of a subnet route does not end");
        }
    }
}

impl OverlayRuntime {
    /// Phase 1 — register a peer's approved subnet routes in the crypto-router
    /// (so packets to those CIDRs encapsulate to it) and install the matching OS
    /// routes via the overlay NIC. No-op when the peer advertised none.
    pub(super) async fn install_subnets(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        node_id: ObjectId,
        pubkey: [u8; 32],
        subnets: &[crate::overlay::router::Cidr],
    ) {
        // P5/A1 — the generic subnet-install path NEVER installs a default route.
        // Approving `0.0.0.0/0` on an exit node fans it into every peer's netmap
        // `routes`; without this filter each client would install it here
        // unconditionally — into the crypto-router's allowed_ips AND an OS default
        // route — hijacking the whole fleet's egress with zero opt-in. Default
        // routing toward a CHOSEN exit node is a separate, opt-in path
        // (split-default `/1`s + carrier-endpoint exemptions) that never flows
        // through this generic installer. #4279 — the route guard re-asserts
        // through the same filter (`installable_subnets`), so it never defends
        // a prefix this refused.
        let filtered = installable_subnets(subnets);
        let refused = filtered.len() != subnets.len();
        let filtered = self.not_our_own(filtered);
        if refused {
            warn!(
                peer = %node_id,
                "overlay: dropped advertised default route(s) from a peer's subnets \
                 (exit-node routing is opt-in — a /0 is never auto-installed)"
            );
        }
        let conflicts = wg.set_peer_subnets(pubkey, &filtered);
        warn_subnet_conflicts(node_id, &conflicts);
        for c in &filtered {
            let cidr = c.to_string();
            if let Err(e) = tun.add_cidr_route(&cidr).await {
                debug!(peer = %node_id, %cidr, %e, "overlay: subnet route not installed");
            } else {
                info!(peer = %node_id, %cidr, "overlay: subnet route installed (router peer)");
            }
        }
    }

    /// A promoted probe has to end with the subnet routes an install leaves. A
    /// probe is promoted INTO the peer's crypto-routes, which hold them as long
    /// as its old carrier does; but a carrier that died while the probe was out
    /// (`remove_peer`) took them along, and the `/32` alone comes back with the
    /// promotion. Then the OS still routes the CIDRs into the TUN and nothing
    /// there owns them, until the next install.
    ///
    /// The routes are the netmap's of NOW, not of the probe's start, so one
    /// revoked in between stays gone. Nothing is written when they already hold:
    /// an exit peer keeps its split-default, which
    /// [`install_subnets`](Self::install_subnets) would drop until the next
    /// reconcile.
    pub(super) async fn keep_subnets(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        node_id: ObjectId,
        pubkey: [u8; 32],
        current_peers: &HashMap<ObjectId, NetmapPeer>,
    ) {
        let approved = current_peers
            .get(&node_id)
            .and_then(peer_config_from_netmap)
            .map(|c| installable_subnets(&c.subnets))
            .unwrap_or_default();
        let approved = self.not_our_own(approved);
        if installable_subnets(&wg.peer_subnets(&pubkey)) != approved {
            self.install_subnets(wg, tun, node_id, pubkey, &approved)
                .await;
        }
    }

    /// What is known of the view from outside. Never held across an await.
    pub(super) fn outside(&self) -> std::sync::MutexGuard<'_, Outside> {
        self.outside.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Without the networks that this computer is in itself, as the last look says
    /// ([`Outside`]). Only the same network: a larger one leaves the computer's own
    /// alone, whose prefix is the longer one, and the rest of it is wanted.
    fn not_our_own(
        &self,
        mut subnets: Vec<crate::overlay::router::Cidr>,
    ) -> Vec<crate::overlay::router::Cidr> {
        let outside = self.outside();
        subnets.retain(|c| !outside.leaves_out(c));
        subnets
    }

    /// The exit peer's entry while it carries our egress ([`exit_peer_allowed_ips`]),
    /// without a network of our own.
    fn exit_entry(&self, exit: &NetmapPeer) -> Vec<crate::overlay::router::Cidr> {
        self.not_our_own(exit_peer_allowed_ips(exit))
    }

    /// The list of this computer's networks, if it is at hand. If not it is asked for, and
    /// the answer is an arm of the loop (`networks`), which never waits for it (#3471).
    /// Without a router's subnet nobody needs it.
    pub(super) fn networks_at_hand(
        &self,
        networks: &mut OwnAddresses,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
    ) -> Option<Listed> {
        if current_peers.values().all(|p| p.routes.is_empty()) {
            return None;
        }
        let listed = self.adapters.at_hand(own_lan::LISTED);
        if listed.is_none() {
            networks.ask();
        }
        listed
    }

    /// Look which networks this computer is in, and which of them are a router's. Returns
    /// what [`Outside::look`] does.
    pub(super) fn look_at_own_networks(
        &self,
        tun: &Arc<dyn TunIo>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        listed: Option<Listed>,
    ) -> Option<Vec<crate::overlay::router::Cidr>> {
        let own = listed.map(|here| tun.own_networks(&here));
        self.outside().look(own, current_peers)
    }

    /// The computer may be in another network than before, or the view from outside has
    /// changed: a subnet that is its own network now comes out, and one that is not any
    /// more goes in.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn follow_own_networks(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        by_node: &HashMap<ObjectId, Installed>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        listed: Option<Listed>,
        waves: &Waves,
    ) {
        let Some(joined) = self.look_at_own_networks(tun, current_peers, listed) else {
            return;
        };
        let routers = current_peers.iter().filter(|(_, p)| !p.routes.is_empty());
        let routers: Vec<_> = routers.map(|(id, p)| (*id, p.routes.clone())).collect();
        self.follow_routes(wg, tun, by_node, current_peers, &routers, &joined, waves)
            .await;
    }

    /// The subnet routes of a connected router follow each netmap: one that was approved
    /// or offered since its connection was installed goes in now, and one that was taken
    /// away leaves the crypto-router and the OS together. `before` is what the netmap's
    /// peers had before it. Until now a route waited for the peer's next carrier, and a
    /// standing one could go without it for days.
    ///
    /// The rules are [`install_subnets`](Self::install_subnets)': no default route goes in
    /// here, and the split-default of our exit stays in its entry. Only a peer with a
    /// carrier has routes: the others' go in as they are installed. An OS route is one for
    /// all routers of a CIDR, so it stays while another connected one has it. Nothing is
    /// written where nothing changed.
    pub(super) async fn follow_subnets(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        by_node: &HashMap<ObjectId, Installed>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        before: &[(ObjectId, Vec<String>)],
        waves: &Waves,
    ) {
        self.follow_routes(wg, tun, by_node, current_peers, before, &[], waves)
            .await;
    }

    /// [`follow_subnets`](Self::follow_subnets). `joined` are the subnets that are left
    /// out since: their routes come out also where the router has no connection now.
    #[allow(clippy::too_many_arguments)]
    async fn follow_routes(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        by_node: &HashMap<ObjectId, Installed>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        before: &[(ObjectId, Vec<String>)],
        joined: &[crate::overlay::router::Cidr],
        waves: &Waves,
    ) {
        use crate::overlay::router::Cidr;
        let parsed = |routes: &[String]| -> Vec<Cidr> {
            let cidrs = routes.iter().filter_map(|r| Cidr::parse(r));
            installable_subnets(&cidrs.collect::<Vec<_>>())
        };
        let mut gone: Vec<Cidr> = Vec::new();
        for (id, had) in before {
            let approved = current_peers.get(id).map(|np| parsed(&np.routes));
            let approved = approved.unwrap_or_default();
            let had = parsed(had);
            gone.extend(
                had.iter()
                    .filter(|c| !approved.contains(c) || joined.contains(c)),
            );
            let Some(peer) = by_node.get(id) else {
                continue;
            };
            let approved = self.not_our_own(approved);
            let entry = wg.peer_subnets(&peer.pubkey);
            let held = installable_subnets(&entry);
            let new: Vec<Cidr> = approved
                .iter()
                .copied()
                .filter(|c| !held.contains(c))
                .collect();
            let left = held.iter().filter(|c| !approved.contains(c));
            let left: Vec<Cidr> = left.copied().collect();
            if new.is_empty() && left.is_empty() {
                continue;
            }
            let ours = entry.into_iter().filter(|c| c.is_default_route());
            let entry: Vec<Cidr> = approved.into_iter().chain(ours).collect();
            warn_subnet_conflicts(*id, &wg.set_peer_subnets(peer.pubkey, &entry));
            for cidr in new {
                match tun.add_cidr_route(&cidr.to_string()).await {
                    Ok(()) => {
                        info!(peer = %id, %cidr, "overlay: subnet route installed (its router was connected already)");
                    }
                    Err(e) => debug!(peer = %id, %cidr, %e, "overlay: subnet route not installed"),
                }
            }
            gone.extend(left);
        }
        // Behind every entry: a CIDR handed to another router keeps its OS route.
        let served: Vec<Cidr> = by_node
            .values()
            .flat_map(|peer| wg.peer_subnets(&peer.pubkey))
            .collect();
        gone.retain(|c| !served.contains(c));
        gone.sort_unstable_by_key(|c| c.to_string());
        gone.dedup();
        if gone.is_empty() {
            return;
        }
        // A wave under way was made while they were defended, and would put them back. One
        // that does not end may still do that, which is less than a loop that stands still.
        let _wave = waves.ended().await;
        // What is not out by then goes on behind the loop. A route that is offered again
        // meanwhile may go with it, and the next wave puts that one back.
        let out = tokio::spawn(take_out(tun.clone(), gone));
        let _ = tokio::time::timeout(LOOP_WAITS, out).await;
    }

    /// P5 exit-node — reconcile default-route capture toward the chosen exit
    /// peer. No-op unless `exit_node` is configured. Idempotent + safe to call
    /// after every carrier change: it pins any newly-needed carrier exemptions
    /// FIRST, and only once EVERY required endpoint is exempted does it install
    /// the split-default — so a missing exemption can never sever the very tunnel
    /// that carries the mesh + coordination path (the load-bearing bootstrap
    /// safety, R1/D3). An address of the server's that only a lookup has named is
    /// not a required one (FR-171). Withdraws the capture (egress reverts to the
    /// never-deleted OS default) if the chosen peer leaves, loses its
    /// carrier/approval, or a required exemption can't be pinned.
    pub(super) async fn reconcile_exit_routing(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        by_node: &HashMap<ObjectId, Installed>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        state: &mut ExitRoutingState,
    ) {
        let Some(selector) = self.exit_node.as_deref() else {
            return; // not an exit-node client — inert
        };
        // FR-171 — also while the exit is not ready: its list then has the server's
        // addresses as the uplink's own lookups name them.
        state.follow_servers(&self.exit_server_ips, &self.exit_server_names);

        // The chosen exit must be present, reachable-with-a-live-carrier, AND an
        // admin-approved exit node. Any miss → withdraw the capture, record the
        // (distinct) split-tunnel reason for `roomler status`, and wait.
        let (exit_id, exit_np, exit_pubkey) = match exit_readiness(selector, current_peers, by_node)
        {
            Ok(v) => v,
            Err(reason) => {
                self.withdraw_exit_routing(wg, tun, by_node, current_peers, state)
                    .await;
                note_withheld(state, selector, reason);
                return;
            }
        };

        // A NAME selector that now resolves somewhere else. Overlay names are
        // released on device removal and reusable, so following the label would
        // hand this host's whole internet egress to a machine the operator never
        // chose. Fail closed and say what to do about it.
        if exit_selector_drifted(state.pinned_exit, selector, exit_id) {
            self.withdraw_exit_routing(wg, tun, by_node, current_peers, state)
                .await;
            note_withheld(
                state,
                selector,
                "exit-node name now resolves to a DIFFERENT machine — set overlay_exit_node to the node-id hex to pin it",
            );
            return;
        }
        state.pinned_exit = Some(exit_id);

        // FR-97 P1a — a pin holds only while the uplink it was made through
        // does. A device that re-reads its uplink (macOS since P1a, Linux and
        // Windows since P0e) names the pins that no longer hold, through the
        // old uplink or gone from the table; each is re-pinned through the
        // current one, and one
        // that cannot be is DELETED before it is forgotten. A host route left
        // on a next hop that no longer answers black-holes the very endpoint
        // it was pinned for, the coordination server included, and once
        // untracked no teardown would ever remove it.
        let now = Instant::now();
        if !state.exemptions.is_empty() && exemption_recheck_due(state.exemptions_checked_at, now) {
            state.exemptions_checked_at = Some(now);
            let pinned: Vec<IpAddr> = state.exemptions.iter().copied().collect();
            for ip in tun.stale_host_exemptions(&pinned).await {
                match tun.add_host_exemption(ip).await {
                    Ok(()) => {
                        state.exemption_failures.remove(&ip);
                        info!(%ip, "overlay exit-node: re-pinned a carrier exemption through the current uplink");
                    }
                    Err(e) => {
                        tun.del_host_exemption(ip).await;
                        state.exemptions.remove(&ip);
                        let err = e.to_string();
                        if note_exemption_failure(state, ip, &err) {
                            warn!(%ip, %err, "overlay exit-node: a carrier exemption stopped holding and cannot be re-pinned — removed it and will try again; where the exit needs it, that family's egress is withheld (v6: fail-closed) until it pins");
                        }
                    }
                }
            }
        }

        // Pin any exemptions we don't yet hold, BEFORE (re)installing the /1s —
        // the coturn set grows as relay carriers appear, so re-run on churn. So does
        // the server's own: a start can stand on one address of it before any lookup
        // has named the others (FR-171).
        let ranked = state.servers_by_rank();
        let mut servers = Vec::new();
        let mut left_out = 0;
        for (n, (ip, server)) in ranked.iter().enumerate() {
            if server.in_use || (n < SERVER_ADDRESSES && !server.old) {
                servers.push(*ip);
            } else if server.place.is_some() {
                left_out += 1;
            }
        }
        if left_out > state.servers_left_out {
            state.servers_left_out = left_out;
            info!(
                left_out,
                exempt = servers.len(),
                "overlay exit-node: the coordination server's name has more addresses than are exempted — the others go through the exit"
            );
        }
        let want = exit_exemption_set(&servers, by_node);
        // FR-171 — and what the exit cannot do without: of the server's, those that the
        // overlay started with and those that a connection stands on. One that only a
        // lookup has named is no reason to hold the exit back, or to take it down in the
        // middle of its use.
        servers.retain(|ip| {
            state.servers[ip].in_use || self.exit_server_ips.iter().any(|f| f.to_canonical() == *ip)
        });
        let must = exit_exemption_set(&servers, by_node);
        state.exemption_failures.retain(|ip, _| want.contains(ip));
        for ip in &want {
            if state.exemptions.contains(ip) {
                continue;
            }
            match tun.add_host_exemption(*ip).await {
                Ok(()) => {
                    state.exemptions.insert(*ip);
                    state.exemption_failures.remove(ip);
                    info!(%ip, "overlay exit-node: pinned carrier-endpoint exemption via the current uplink");
                }
                Err(e) => {
                    // FR-97 P1a — once per cause, not once per reconcile.
                    let err = e.to_string();
                    let news = note_exemption_failure(state, *ip, &err);
                    if news && ip.is_ipv4() && !must.contains(ip) {
                        warn!(%ip, %err, "overlay exit-node: could not pin an address that a lookup named for the coordination server — the exit goes on without it, and it is tried again");
                    } else if news {
                        warn!(%ip, %err, "overlay exit-node: FAILED to pin a carrier exemption — withholding default routing to avoid a self-wedge");
                    }
                }
            }
        }

        // FR-171 — what the server has left goes last, once everything wanted is in, and
        // before that only as far as there are too many. A relay on the same address
        // keeps its pin.
        let v4_in = |of: &HashSet<IpAddr>| {
            let mut v4 = of.iter().filter(|ip| ip.is_ipv4());
            v4.all(|ip| state.exemptions.contains(ip))
        };
        let (all_in, v4_ok) = (v4_in(&want), v4_in(&must));
        let mut pinned = 0;
        for (ip, server) in ranked {
            if !state.exemptions.contains(&ip) {
                continue;
            }
            pinned += 1;
            let goes = pinned > SERVER_ADDRESSES || (server.old && all_in);
            if server.in_use || !goes {
                continue;
            }
            state.servers.remove(&ip);
            if !want.contains(&ip) && state.exemptions.remove(&ip) {
                tun.del_host_exemption(ip).await;
                info!(%ip, "overlay exit-node: removed the exemption of an address that the coordination server has left");
            }
        }

        // BLOCKER-1 safety gate — the v4 split-default gates ONLY on the v4
        // exemptions (server A-records + coturn workers). A v6-exemption failure
        // (e.g. roomler.ai has an AAAA but this host has no v6 default route, so
        // its `/128` can't pin) must NEVER withhold v4 exit — v6 is handled
        // separately below and simply stays fail-closed. Without this split, a
        // pure-v6 feature would regress shipped v4 the moment roomler.ai gained
        // an AAAA.
        if !v4_ok {
            // FR-97 P1a — the device's own cause, not a guess at one. Asked before the
            // withdrawal, which takes out the pins that are in.
            let reason = exemption_withheld_reason(&must, state);
            self.withdraw_exit_routing(wg, tun, by_node, current_peers, state)
                .await;
            note_withheld(state, selector, &reason);
            return;
        }

        // Install (or move) the split-default toward the exit peer (idempotent):
        // the two v4 /1 halves into its WG allowed_ips + as OS routes, plus the
        // two v6 /1 halves as OS routes into the overlay NIC. The v6 halves either
        // FORWARD (v6 egress) or blackhole (fail-closed) depending on `v6_exit`,
        // set below — the routes themselves are identical either way.
        if !(state.split_default_installed && state.active_peer == Some(exit_id)) {
            let allowed = self.exit_entry(&exit_np);
            warn_subnet_conflicts(exit_id, &wg.set_peer_subnets(exit_pubkey, &allowed));
            state
                .through_exit
                .get_or_insert_with(crate::ctl_dns::ThroughExit::begin);
            for cidr in SPLIT_DEFAULT_V4.iter().chain(SPLIT_DEFAULT_V6.iter()) {
                if let Err(e) = tun.add_cidr_route(cidr).await {
                    warn!(%cidr, %e, "overlay exit-node: split-default route not installed");
                }
            }
            state.split_default_installed = true;
            self.outside().on_exit = true;
            state.active_peer = Some(exit_id);
            state.withheld_reason = None;
            info!(peer = %exit_id, exit = %selector, "overlay exit-node: v4 default egress now routes through the exit peer");
        } else if split_default_missing(&wg.peer_subnets(&exit_pubkey)) {
            // FR-97 — a re-install of the exit peer (a carrier rebuilt, a
            // netmap update) runs the generic `install_subnets`, which REPLACES
            // its allowed-IPs with its real subnets: the `/1` halves are gone
            // while `split_default_installed` still says they are in. The OS
            // `/1`s keep routing into the TUN, every packet finds no peer, and
            // all v4 egress is black-holed until a restart. Field (tart Mac
            // exit clients, 0.4.134 and a candidate): twice, each right after
            // `dropped advertised default route(s) … peer=<the exit>`, with
            // `roomler status` still saying `active`. Re-asserted on every
            // reconcile, as `v6_exit` is below (MAJOR-3).
            let allowed = self.exit_entry(&exit_np);
            warn_subnet_conflicts(exit_id, &wg.set_peer_subnets(exit_pubkey, &allowed));
            warn!(peer = %exit_id, exit = %selector, "overlay exit-node: a re-install of the exit peer had dropped its split-default — re-asserted (v4 egress was black-holed since)");
        }

        // S3b — global IPv6 egress, INDEPENDENT of v4 and re-asserted every
        // reconcile so a `remove_peer`-clear during a relay↔direct carrier
        // reinstall self-repairs (MAJOR-3). Enable only when EVERY v6 exemption
        // (the coordination server's AAAA) is pinned, so the WS-over-v6 control
        // channel stays direct (MAJOR-1). Otherwise `v6_exit=None` keeps the `::/1`
        // routes as a fail-closed blackhole — v6 never leaks, and v4 is unaffected.
        // #3562 — and only when the exit does not say it serves IPv4 only: v6
        // sent to such an exit went nowhere, silently.
        let v6_pinned = want
            .iter()
            .filter(|ip| ip.is_ipv6())
            .all(|ip| state.exemptions.contains(ip));
        match v6_egress(exit_np.exit_serves_v6, v6_pinned) {
            Ok(()) => {
                wg.set_v6_exit(Some(exit_pubkey));
                state.v6_withheld_reason = None;
                if state.v6_active != Some(true) {
                    state.v6_active = Some(true);
                    info!(peer = %exit_id, "overlay exit-node: global IPv6 egress now routes through the exit peer");
                }
            }
            Err(why) => {
                wg.set_v6_exit(None);
                if state.v6_active != Some(false) || state.v6_withheld_reason != Some(why) {
                    state.v6_active = Some(false);
                    state.v6_withheld_reason = Some(why);
                    warn!(exit = %selector, "overlay exit-node: IPv6 egress WITHHELD ({why}) — v6 stays fail-closed while v4 routes through the exit");
                }
            }
        }

        // S4b — exit-node DNS steering, coupled to the v4 split-default so DNS can
        // never route to the exit while egress doesn't. Idempotent (`!dns_steered`).
        // When MagicDNS is on, gated on a live local resolver (`dns_bound`, known
        // before the first reconcile) — steering "." at a dead :53 would blackhole
        // ALL DNS. A not-bound resolver is left unsteered (working local DNS beats a
        // blackhole) and surfaced via `dns_steered=false` in `roomler status`.
        // FR-97 P0c-3 — and never from a netstack node ([`dns_steer_allowed`]).
        // One that was not started is tried again: once the purge beside it has ended
        // (the loop hears that), else less often each time.
        if dns_steer_allowed(state)
            && state.dns_again.due(Instant::now())
            && let Some(target) = state.dns_target
        {
            let steer = steer_dns(target, state).await;
            state.dns_part = cfg!(target_os = "linux") && steer != Step::Done;
            match steer {
                Step::Done => {
                    state.dns_steered = true;
                    state.dns_again.over();
                    info!(exit = %selector, "overlay exit-node: DNS now steers all queries through the exit (no DNS leak)");
                }
                Step::Refused => {
                    debug!(exit = %selector, "overlay exit-node: DNS steer command failed (resolvectl/NRPT unavailable?) — DNS NOT steered");
                }
                due @ (Step::NotStarted | Step::CannotStart) => {
                    if note_dns_is_due(state, due) {
                        info!(exit = %selector, "overlay exit-node: DNS NOT steered yet, it is tried again");
                    }
                }
            }
        }
        debug_assert!(
            !state.dns_steered
                || (state.split_default_installed
                    && (state.dns_magic_domain.is_none() || state.dns_bound)),
            "exit-node DNS steered without an active split-default + a live local resolver"
        );
    }

    /// The exit is not to be routed through now: tear down what is installed, or take
    /// out the DNS steer that an earlier teardown could not.
    async fn withdraw_exit_routing(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        by_node: &HashMap<ObjectId, Installed>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        state: &mut ExitRoutingState,
    ) {
        if state.split_default_installed {
            self.teardown_exit_routing(wg, tun, by_node, current_peers, state)
                .await;
        } else if state.dns_is_to_go() && state.dns_again.due(Instant::now()) {
            unsteer_dns(state).await;
        }
        if !state.split_default_installed && !state.dns_is_to_go() {
            state.through_exit = None;
        }
    }

    /// P5 exit-node — revert everything [`reconcile_exit_routing`] installed:
    /// drop the split-default OS routes, reset the (former) exit peer's WG
    /// `allowed_ips` back to its real subnets (so it keeps working as a normal /
    /// subnet-router peer), and remove the carrier exemptions. Idempotent. NB:
    /// `process::exit` paths (watchdog stall, self-update) bypass this — a
    /// synchronous pre-exit cleanup + a boot-time stale-route reconciler are the
    /// A2 follow-up (S3.5); the split-default self-heals regardless (the OS
    /// default was never deleted).
    pub(super) async fn teardown_exit_routing(
        &self,
        wg: &mut WgDevice,
        tun: &Arc<dyn TunIo>,
        by_node: &HashMap<ObjectId, Installed>,
        current_peers: &HashMap<ObjectId, NetmapPeer>,
        state: &mut ExitRoutingState,
    ) {
        if !state.split_default_installed
            && state.exemptions.is_empty()
            && state.active_peer.is_none()
            && !state.dns_is_to_go()
        {
            return;
        }
        for cidr in SPLIT_DEFAULT_V4.iter().chain(SPLIT_DEFAULT_V6.iter()) {
            tun.del_cidr_route(cidr).await;
        }
        // Reset the former exit peer's allowed_ips to its real subnets, if it's
        // still installed + in the netmap (else its Tunn is already gone).
        if let Some(id) = state.active_peer
            && let (Some(inst), Some(np)) = (by_node.get(&id), current_peers.get(&id))
        {
            let real: Vec<crate::overlay::router::Cidr> = peer_config_from_netmap(np)
                .map(|c| c.subnets)
                .unwrap_or_default()
                .into_iter()
                .filter(|c| !c.is_default_route())
                .collect();
            warn_subnet_conflicts(id, &wg.set_peer_subnets(inst.pubkey, &real));
        }
        for ip in state.exemptions.drain() {
            tun.del_host_exemption(ip).await;
        }
        // S3b — stop routing global v6 to the (now former) exit; global v6 reverts
        // to the physical uplink once the `::/1` routes above are removed.
        wg.set_v6_exit(None);
        // S4b — revert DNS steering (drop the "." catch-all). With MagicDNS on the
        // P2 suffix rule stays, so overlay names keep resolving; otherwise the
        // physical resolver is restored.
        if state.dns_is_to_go() {
            unsteer_dns(state).await;
        }
        state.split_default_installed = false;
        self.outside().on_exit = false;
        state.active_peer = None;
        state.v6_active = None;
        state.v6_withheld_reason = None;
        info!("overlay exit-node: default routing torn down; egress reverted to the local uplink");
    }
}

#[cfg(test)]
mod cadence_tests {
    use super::*;

    #[test]
    fn no_watch_is_always_the_2s_tick() {
        // Pre-P4 behaviour exactly — env is irrelevant without a subscription.
        assert_eq!(route_guard_cadence(false, None), ROUTE_GUARD_TICK);
        assert_eq!(
            route_guard_cadence(false, Some("300".into())),
            ROUTE_GUARD_TICK
        );
    }

    #[test]
    fn live_watch_demotes_to_heartbeat_with_env_override() {
        assert_eq!(route_guard_cadence(true, None), ROUTE_GUARD_HEARTBEAT);
        assert_eq!(
            route_guard_cadence(true, Some("2".into())),
            ROUTE_GUARD_TICK,
            "the documented operator revert to the old cadence"
        );
        assert_eq!(
            route_guard_cadence(true, Some(" 120 ".into())),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn garbage_or_out_of_range_env_falls_back_to_heartbeat() {
        for bad in ["0", "1", "301", "fast", "", "-5"] {
            assert_eq!(
                route_guard_cadence(true, Some(bad.into())),
                ROUTE_GUARD_HEARTBEAT,
                "input {bad:?} must fall back, never disable the guard"
            );
        }
    }
}
