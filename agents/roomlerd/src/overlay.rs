// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Agent-side overlay-network glue (Phase 3b).
//!
//! Bridges the agent's WS signaling loop to the shared
//! [`OverlayRuntime`](tunnel_core::overlay::runtime::OverlayRuntime): on
//! connect it spawns the runtime (relay mode) and returns the channel its
//! `ServerMsg::Overlay*` events flow into; the WS read loop forwards those
//! via [`intercept`].
//!
//! Two overlay surfaces, picked at runtime:
//! * **`overlay-l3`** — a real OS TUN (`SystemTun`). The agent runs privileged
//!   (service), so the device + routes come up directly. The default when no
//!   netstack port is set.
//! * **`overlay-netstack`** — a userspace smoltcp stack + a loopback SOCKS5
//!   front, the OS-free twin: on a locked-down host (full-tunnel VPN) the mesh
//!   is reachable with NO OS routing. Opt in with the env var
//!   `ROOMLERD_OVERLAY_NETSTACK_SOCKS=<port>`.
//!
//! Default-OFF regardless: `overlay_enabled` config **and** a build carrying
//! the relevant feature are both required to join the mesh.

use std::sync::Arc;

use roomler_ai_remote_control::signaling;
use roomler_ai_remote_control::signaling::{ClientMsg, ServerMsg};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use tunnel_core::env::node_env;
use tunnel_core::localapi;
use tunnel_core::localapi::OverlayView;
use tunnel_core::overlay::WgKeypair;
use tunnel_core::overlay::runtime::{
    DerpMuxFactory, OverlayEvent, OverlayRuntime, RegionalDerpFactory, TunFactory,
};
#[cfg(feature = "overlay-l3")]
use tunnel_core::overlay::tun::SystemTun;
use tunnel_core::overlay::tun::TunIo;

use crate::config::AgentConfig;
use tunnel_core::look::Look;
use tunnel_core::overlay::adapters::Adapters;

/// Overlay MTU: 1280, the IPv6 minimum. A full packet is 1340 to 1382 B on the wire,
/// by carrier, so an uplink below that carries it in fragments or not at all (#2819).
const OVERLAY_MTU: u16 = 1280;

/// rc.307 (B) — everything a spawned runtime's behavior was derived from.
/// A reconnect with an EQUAL fingerprint re-attaches the persistent runtime
/// (carriers survive); any difference spawns a fresh one (the old dies when
/// its last event-sender clone drops). Live-read env flags (MBB, DERP, tier
/// gates, …) are deliberately NOT here — `make_join` re-reads them on every
/// re-join, so they don't need a rebuild.
#[derive(Clone, PartialEq)]
struct RuntimeFingerprint {
    wg_public_key: String,
    netstack_port: Option<u16>,
    advertised_routes: Vec<String>,
    exit_node: Option<String>,
    tenant_id: String,
    server_url: String,
}

/// This computer's LAN addresses: the overlay's own question about them.
pub(crate) use tunnel_core::overlay::adapters::HERE as LAN;

struct RuntimeSlot {
    fingerprint: RuntimeFingerprint,
    /// [`tell_lan`] of the newest connect, which ends the one before it.
    lan_look: Option<crate::signaling::AbortOnDrop>,
    evt_tx: mpsc::Sender<OverlayEvent>,
    /// #5343 — the runtime's task, which [`end_org`] waits for. A slot that goes
    /// another way lets it run to its end by itself.
    run: Option<tokio::task::JoinHandle<()>>,
}

/// #3471 — tells a runtime what the look at the LAN addresses found, once more
/// looks have ended than `before`. The LAN is the ONE input that changes while
/// a runtime lives (the fingerprint is process-immutable: config changes restart
/// the daemon). After a network move its direct sockets are bound to dead
/// addresses, and it binds them anew in place (`OverlayEvent::LanFound`).
///
/// - In a task of its own: on a busy computer a look can take over a minute,
///   and one can hang for good. It holds neither the connect, nor the runtime
///   of a tenant that is switched off.
/// - The runtime compares, not this: only the sockets' owner knows what they
///   are bound to by now. The set of the last connect does not say it: a move
///   can come between the bind and the first answer, and the network monitor
///   moves the sockets too.
fn tell_lan(
    lan: &'static Look<Arc<Adapters>>,
    before: u64,
    evt_tx: &mpsc::Sender<OverlayEvent>,
) -> Option<crate::signaling::AbortOnDrop> {
    let evt_tx = evt_tx.downgrade();
    let tell = async move {
        let found = lan.after_or_say(before).await;
        if let (Some(found), Some(evt_tx)) = (found, evt_tx.upgrade()) {
            // The IPs only, not the ifindexes: Windows renumbers those on
            // adapter events without the addresses changing, and the direct
            // sockets are bound to addresses.
            let lan_ips = found.lan_ips();
            let _ = evt_tx.send(OverlayEvent::LanFound { lan_ips }).await;
        }
    };
    Some(crate::signaling::AbortOnDrop(tokio::spawn(tell)))
}

/// rc.307 (B) — the process-lifetime runtime slots. The overlay runtime used
/// to be scoped to ONE control-WS session (every server deploy / pod roll /
/// receive-liveness cycle tore down all carriers and rebuilt from empty —
/// which relay-locks a corp-VPN'd host whose firewall only grandfathers
/// established UDP flows). Now the first session spawns the runtime and
/// every later session RE-ATTACHES it (`OverlayEvent::Reattach`): the
/// runtime swaps its outbound sender, re-joins, and reconciles the reply
/// netmap against live state. The data plane (TUN, WG peers, carriers)
/// keeps flowing through the whole control-plane outage.
///
/// Multi-org P2c — keyed by TENANT: each org supervisor owns its own
/// persistent runtime, so org B's fresh spawn can never evict org A's
/// re-attach entry (a single slot would ping-pong and both orgs would
/// rebuild-from-empty on every reconnect — exactly the churn rc.307 killed).
static RUNTIME_SLOTS: std::sync::Mutex<std::collections::BTreeMap<String, RuntimeSlot>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// #4367 — does this tenant's overlay runtime still run? The LocalAPI's
/// `peers` answer asks it before it lists what an org's mesh holds, that org's
/// control socket up or down (#4461): the runtime outlives the socket, but its
/// view (a watch) keeps the last list it published after the runtime ends, so
/// "the view has peers" is no proof that the data plane still holds them.
///
/// No slot: the overlay is off for the tenant ([`maybe_start`] removed it) or
/// never started in this process. A closed channel: the runtime ended (its
/// receiver dropped), whatever ended it.
pub fn runtime_alive(tenant: &str) -> bool {
    RUNTIME_SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(tenant)
        .is_some_and(|s| !s.evt_tx.is_closed())
}

/// R4 — the per-tenant CENTRAL DERP mux, exposed to the tunnel plane for the
/// `quic-derp-v1` flavor. `Weak` so a mux that died with its runtime reads
/// as absent instead of leaking; the stored hex is the node's own pubkey
/// (the mux registered with it — one identity per tenant enrollment).
static DERP_TUNNEL_MUXES: std::sync::Mutex<
    std::collections::BTreeMap<
        String,
        (
            std::sync::Weak<tunnel_core::transport::derp::DerpMux>,
            String,
        ),
    >,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// R4 — the PRIMARY enrollment's tenant id, set once at daemon start. The
/// tunnel plane's derp flavor is primary-org-scoped (declared routes are;
/// the reconciler parks non-primary routes), and the flow supervisor has no
/// per-org context — this is its bridge to the right mux.
pub static PRIMARY_TENANT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn register_derp_tunnel_mux(tenant: &str, mux: &Arc<tunnel_core::transport::derp::DerpMux>) {
    DERP_TUNNEL_MUXES.lock().unwrap().insert(
        tenant.to_string(),
        (
            Arc::downgrade(mux),
            tunnel_core::transport::derp::pubkey_hex(&mux.self_pubkey()),
        ),
    );
}

/// R4 — the PRIMARY org's live DERP mux + identity as a tunnel handle, or
/// `None` when the overlay/derp is down or not yet started (callers fall
/// back to the classic transport ladder).
pub(crate) fn primary_derp_tunnel_handle() -> Option<tunnel_core::transport::derp::DerpTunnelHandle>
{
    derp_tunnel_handle(PRIMARY_TENANT_ID.get()?)
}

/// R4 — a specific tenant's live DERP mux + identity as a tunnel handle.
pub(crate) fn derp_tunnel_handle(
    tenant: &str,
) -> Option<tunnel_core::transport::derp::DerpTunnelHandle> {
    let slots = DERP_TUNNEL_MUXES.lock().unwrap();
    let (weak, hex) = slots.get(tenant)?;
    let mux = weak.upgrade()?;
    Some(tunnel_core::transport::derp::DerpTunnelHandle {
        mux,
        self_pubkey_hex: hex.clone(),
    })
}

/// Multi-org v2 — the ONE process-wide shared carrier plane every org's
/// engine attaches to when `overlay_shared_carrier` is on (one stable
/// direct-socket set for the whole daemon; receiver-index demux). Created on
/// first use, process-lifetime — the plane must outlive
/// any single org's session churn.
static SHARED_PLANE: std::sync::Mutex<
    Option<std::sync::Arc<tunnel_core::overlay::carrier_plane::CarrierPlane>>,
> = std::sync::Mutex::new(None);

/// The plane when the flag is on (`OVERLAY_SHARED_CARRIER` / config
/// `overlay_shared_carrier`, built-in default ON since rc.339 — explicit
/// `false` is the kill switch), else `None` — the runtime then binds
/// per-runtime sockets exactly as before.
fn shared_carrier_plane()
-> Option<std::sync::Arc<tunnel_core::overlay::carrier_plane::CarrierPlane>> {
    if !tunnel_core::env::flag("OVERLAY_SHARED_CARRIER", true) {
        return None;
    }
    let mut g = SHARED_PLANE.lock().unwrap_or_else(|e| e.into_inner());
    Some(
        g.get_or_insert_with(tunnel_core::overlay::carrier_plane::CarrierPlane::new)
            .clone(),
    )
}

fn fingerprint_of(cfg: &AgentConfig, keypair: &WgKeypair) -> RuntimeFingerprint {
    RuntimeFingerprint {
        wg_public_key: keypair.public_base64(),
        netstack_port: netstack_socks_port(cfg),
        advertised_routes: cfg.effective_overlay_advertised_routes(),
        exit_node: cfg.overlay_exit_node.clone(),
        tenant_id: cfg.tenant_id.clone(),
        server_url: cfg.server_url.clone(),
    }
}

/// If overlay is enabled, spawn the node runtime (relay mode) and return
/// the channel its control events arrive on. `None` when overlay is
/// disabled or the node has no persisted WG key (generated at startup in
/// `main`, so a missing one here means a misconfiguration).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn maybe_start(
    cfg: &AgentConfig,
    // #3471 — the look at the LAN addresses: [`LAN`], or a test's own.
    lan: &'static Look<Arc<Adapters>>,
    // FR-103 — this enrollment's LIVE token. The DERP dialer below outlives
    // the connection that built it (the runtime persists across reconnects),
    // so it reads this per dial rather than keeping a copy.
    token: crate::token_slot::TokenSlot,
    outbound: mpsc::Sender<ClientMsg>,
    peer_view: watch::Sender<OverlayView>,
    derp_ticket_slot: crate::relay_probe::DerpTicketSlot,
    // A2 — the session-services bundle the SSH server is built with. Threaded
    // explicitly (signaling::run already holds the broker) instead of the old
    // `consent::set_shared` process global.
    services: crate::ssh::SessionServices,
) -> Option<mpsc::Sender<OverlayEvent>> {
    if !cfg.overlay_enabled {
        // Drop THIS org's persistent-runtime slot entry: once the sessions'
        // event-sender clones are gone too, its channel closes and it tears
        // down cleanly. Other orgs' runtimes are untouched.
        RUNTIME_SLOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cfg.tenant_id);
        return None;
    }
    let Some(keypair) = cfg
        .overlay_wg_secret_key
        .as_deref()
        .and_then(WgKeypair::from_secret_base64)
    else {
        warn!("overlay enabled but no/invalid WG key persisted; not joining the mesh");
        return None;
    };

    // rc.307 (B) — re-attach the persistent runtime when nothing that shaped
    // it changed. Take the sender clone OUTSIDE the lock before awaiting.
    let fingerprint = fingerprint_of(cfg, &keypair);
    // #3471 — asked for here and never waited for: [`tell_lan`].
    let looks = lan.begin_anew();
    let existing = {
        let slots = RUNTIME_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .get(&cfg.tenant_id)
            .filter(|s| s.fingerprint == fingerprint)
            .map(|s| s.evt_tx.clone())
    };
    if let Some(evt_tx) = existing {
        match evt_tx
            .send(OverlayEvent::Reattach {
                outbound: outbound.clone(),
            })
            .await
        {
            Ok(()) => {
                info!("overlay: re-attached the persistent node runtime (carriers intact)");
                // R4 — the LAN IP set may have moved while the runtime
                // persisted: behind the reattach (control plane), what the look
                // finds (data plane).
                if let Some(s) = RUNTIME_SLOTS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&cfg.tenant_id)
                {
                    s.lan_look = tell_lan(lan, looks, &evt_tx);
                }
                return Some(evt_tx);
            }
            Err(_) => {
                // The runtime exited (self_ip change, TUN failure). Fall
                // through to a fresh spawn.
                info!("overlay: previous node runtime exited; starting fresh");
            }
        }
    }

    let (evt_tx, evt_rx) = mpsc::channel::<OverlayEvent>(64);

    // Pick the overlay surface: the userspace netstack (+ loopback SOCKS front)
    // when `ROOMLERD_OVERLAY_NETSTACK_SOCKS` names a port, else the OS TUN.
    // Either surface can be absent at build time; the helper warns + `None`s,
    // and `?` aborts the (mis)configured start.
    //
    // Multi-org P2c: with `overlay_multi_org` on, every `tun` org (primary
    // included) gets its OWN OS TUN adapter, keyed by its tenant id (below;
    // it replaced the shared-TUN mux W7c deleted). A secondary in `netstack`
    // mode (#2493, `derived_netstack`) takes its own stack and SOCKS front on
    // the port its `[[orgs]]` entry names instead: the flag is device-wide,
    // and it used to send such an org down the TUN path, where `for_org` had
    // already switched it off. The PRIMARY's env-key netstack still yields to
    // the flag, as before. The warning is about that env key, so a `tun`
    // secondary keeping the port it had in netstack mode stays quiet.
    let tun_factory: TunFactory = if cfg.overlay_multi_org && !cfg.derived_netstack {
        if !cfg.derived_org && netstack_socks_port(cfg).is_some() {
            warn!(
                "overlay: OVERLAY_NETSTACK_SOCKS is set but overlay_multi_org is on — \
                 the primary's netstack yields to that flag; using its own OS TUN instead"
            );
        }
        // Multi-org v2 — per-org adapters: each org gets its OWN device
        // (own address space, own route domain; one address per adapter, so
        // OS source selection is trivially correct). THE path since rc.339's
        // 4-host field soak; W7c (overlay v3) deleted the shared-TUN mux +
        // compensation stack it superseded after the ≥7-day fleet-zero
        // counter gate (mux_nat_rewrites / restores / skip_as_source_flips).
        per_org_systun_factory(cfg.tenant_id.clone(), !cfg.derived_org)?
    } else {
        match netstack_socks_port(cfg) {
            // Give the netstack SOCKS front a live mesh view so it can resolve
            // DOMAIN targets (peer name / MagicDNS FQDN → overlay IP). Same channel
            // the runtime publishes to below, so it's stable across reconnects.
            Some(port) => netstack_tun_factory(port, peer_view.subscribe(), &cfg.tenant_id)?,
            None => systun_tun_factory()?,
        }
    };
    // Roomler SSH — when this node opts in, splice a port-intercept shim over
    // whichever device we just chose, so `<overlay ip>:<ssh_port>` terminates in
    // the daemon. Deliberately applied AFTER the mode selection: it decorates
    // the OS-TUN, per-org and netstack factories identically, so SSH behaves the
    // same on a server, a multi-org host and a locked-down corp laptop.
    // No-op (and byte-for-byte the old path) unless `ssh_enabled` is on.
    let tun_factory = crate::ssh::maybe_intercept(tun_factory, cfg, services);
    // P5 exit-node client — resolve the coordination server's IPs NOW, while the
    // uplink is still clean (before any split-default is installed), so exit
    // routing can exempt them. Only when this node opts into an exit node.
    let exit_server_ips = exit_server_ips(cfg).await;
    let exit_server_names = exit_server_names(cfg);

    // Phase D (DERP) — when enabled, provide a factory that opens the persistent
    // `/derp` WS. The runtime calls it lazily when THIS node is UDP-blocked
    // (its srflx gather found nothing) — and, Phase A (overlay v3), also
    // unconditionally when `overlay_derp_floor` is on (the always-on floor:
    // every floor-capable node stays registered so pairs can be floored at
    // birth). When called, it builds the demux, opens the WS (both peers dial
    // OUT over TCP/TLS-443), and returns the mux. Default-ON since rc.203.
    let derp_factory: Option<DerpMuxFactory> = if tunnel_core::overlay::direct::derp_enabled() {
        let ws_url = cfg.ws_url();
        let tenant = cfg.tenant_id.clone();
        let pubkey = keypair.public.to_bytes();
        Some(Box::new(move || {
            let (mux, outbound_rx) = tunnel_core::transport::derp::DerpMux::new(pubkey);
            crate::derp::spawn(&ws_url, token.clone(), &tenant, &mux, outbound_rx);
            // R4 — expose this tenant's central mux to the tunnel plane
            // (the quic-derp-v1 flavor multiplexes over it).
            register_derp_tunnel_mux(&tenant, &mux);
            info!("overlay derp: /derp carrier opened (UDP-blocked tier, or the always-on floor)");
            mux
        }))
    } else {
        None
    };

    // Multi-region DERP — the per-URL regional relay opener the force-DERP
    // handler consults when a push carries a `derp_url`. Reads the admission
    // ticket cached by the signaling loop; no ticket yet ⇒ `None` (the
    // coordinator degrades to the central mux; the WS owner spawned on a
    // later successful open reads the slot per attempt anyway).
    let regional_derp_factory: Option<RegionalDerpFactory> =
        if tunnel_core::overlay::direct::derp_enabled() {
            let tenant = cfg.tenant_id.clone();
            let pubkey = keypair.public.to_bytes();
            let slot = derp_ticket_slot.clone();
            Some(Box::new(move |url: &str| {
                let has_ticket = slot.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                if !has_ticket {
                    warn!(%url, "overlay derp: regional relay pushed but no admission ticket yet");
                    return None;
                }
                let (mux, outbound_rx) = tunnel_core::transport::derp::DerpMux::new(pubkey);
                crate::derp::spawn_regional(url, slot.clone(), &tenant, &mux, outbound_rx);
                info!(%url, "overlay derp: regional /derp carrier opened");
                Some(mux)
            }))
        } else {
            None
        };

    // #4461 — a fresh runtime holds no peer yet, and the channel may still hold
    // the last list of the one before it.
    peer_view.send_replace(OverlayView::default());

    let rt = OverlayRuntime::new_relay(keypair, outbound, tun_factory, OVERLAY_MTU)
        // FR-40 — the epoch persisted next to the key, bumped per rotation;
        // sent as `key_epoch` on the join.
        .with_key_epoch(cfg.overlay_wg_key_epoch)
        // Phase 1 — advertise this node's subnet routes (admin-gated server-side).
        // P5 — plus `0.0.0.0/0` when this node is configured as an exit node.
        .with_advertised_routes(cfg.effective_overlay_advertised_routes())
        // P5 — route THIS node's default egress through a chosen exit peer (with
        // carrier-endpoint exemptions), when `overlay_exit_node` is set.
        .with_exit_node(cfg.overlay_exit_node.clone(), exit_server_ips)
        // FR-171 — and the exemptions follow the server's names from there.
        .with_exit_server_names(exit_server_names)
        // FR-97 P0c-3 — the netstack front, when that is the device chosen
        // above (under multi-org, only for a netstack secondary, #2493): an
        // exit then carries only what the front dials, and the host's DNS is
        // left alone.
        .with_netstack_socks(
            (!cfg.overlay_multi_org || cfg.derived_netstack)
                .then(|| netstack_socks_port(cfg))
                .flatten(),
        )
        // Phase D — LAZY `/derp`: the runtime opens the WS via this factory only
        // if the node is itself UDP-blocked (else no idle WS).
        .with_derp_mux_factory(derp_factory)
        // Multi-region DERP — per-URL regional relay opener (ticket-gated).
        .with_regional_derp_factory(regional_derp_factory)
        // Multi-org v2 — every org's engine shares ONE process-wide socket
        // set (receiver-index demux) instead of racing the port band.
        .with_carrier_plane(shared_carrier_plane())
        // Unification P1 — publish the live mesh view for the LocalAPI so
        // `roomler status` / `peers` see per-device connection types.
        .with_peer_view(peer_view)
        .with_org_primary(!cfg.derived_org);
    // FIELD: endpoints are advertised lazily — the relay coordinator
    // trickles each relayed address post-allocation — so join carries none.
    let run = tokio::spawn(rt.run(evt_rx, Vec::new()));
    info!("overlay: node runtime started (relay mode)");
    // rc.307 (B) — remember it for the next session's re-attach, under THIS
    // org's key. Replacing a fingerprint-mismatched entry drops the old
    // runtime's last stored sender clone; it tears down once the old
    // session's clones are gone too.
    RUNTIME_SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            cfg.tenant_id.clone(),
            RuntimeSlot {
                fingerprint,
                lan_look: tell_lan(lan, looks, &evt_tx),
                evt_tx: evt_tx.clone(),
                run: Some(run),
            },
        );
    Some(evt_tx)
}

/// Resolve the coordination server's host (from `server_url`) to its current
/// IPs. Exit-node routing exempts these from the split-default, and they MUST be
/// resolved BEFORE any `0.0.0.0/1` is installed — once the default is captured,
/// DNS to a remote resolver may itself be swallowed. Best-effort + timeout-bound:
/// an empty result just means the runtime's exemption gate withholds default
/// routing (fail-safe — never a wedge). roomler.ai sits behind nginx/HAProxy and
/// may be multi-A, so every returned address is exempted.
///
/// FR-171 — asked for by the host and port that the control connection is dialled by
/// (`ws_url`, and `server_url` where that is another one), so the list has the address
/// the connection stands on, also where no lookup has answered yet. That can be one of
/// several, so the runtime follows the names from there ([`exit_server_names`]).
pub(crate) async fn exit_server_ips(cfg: &AgentConfig) -> Vec<std::net::IpAddr> {
    use std::collections::HashSet;

    let hosts = exit_server_names(cfg);
    if hosts.is_empty() {
        return Vec::new();
    }
    // #2187 — through `ctl_dns`: the control WS resolves the server the same
    // way, so the exemption pins and the connection agree on the addresses, and
    // a name resolved before never waits on a dead resolver. A first lookup is
    // bounded at `ctl_dns::FIRST_LOOKUP_BOUND` (5 s, as before).
    let mut ips = HashSet::new();
    for host in &hosts {
        let found = tunnel_core::ctl_dns::resolve(host).await;
        ips.extend(found.into_iter().map(|s| s.ip()));
    }
    let host = hosts.join(", ");
    let ips: Vec<_> = ips.into_iter().collect();
    if ips.is_empty() {
        warn!(%host, "overlay exit-node: coordination-server DNS resolve failed; exit routing withholds until exemptions are known");
        return ips;
    }
    info!(
        %host,
        count = ips.len(),
        "overlay exit-node: resolved coordination-server IPs for carrier exemption"
    );
    ips
}

/// FR-171 — the names that [`exit_server_ips`] asks for, each a `host:port`. None
/// without an exit node.
fn exit_server_names(cfg: &AgentConfig) -> Vec<String> {
    if cfg.overlay_exit_node.is_none() {
        return Vec::new();
    }
    let mut hosts: Vec<String> = [cfg.ws_url(), cfg.server_url.clone()]
        .iter()
        .filter_map(|url| crate::ws_connect::front_of_url(url))
        .collect();
    hosts.dedup();
    hosts
}

/// This org's loopback SOCKS5 port for **netstack mode**. `None` (the
/// default) selects OS-TUN mode; a zero value is treated as unset.
///
/// The PRIMARY reads `ROOMLERD_OVERLAY_NETSTACK_SOCKS`, exactly as
/// before. A SECONDARY gets whatever its `[[orgs]]` entry declares and
/// deliberately does NOT fall back to the env key: the port is one TCP
/// listener, so inheriting it would put two orgs on one front — the very
/// thing the per-org split exists to prevent.
fn netstack_socks_port(cfg: &AgentConfig) -> Option<u16> {
    cfg.netstack_socks_port
        .or_else(|| {
            // Only a primary config reaches the env: `for_org` always sets
            // the field explicitly (to the org's value, or None).
            (!cfg.derived_org)
                .then(|| node_env("OVERLAY_NETSTACK_SOCKS"))
                .flatten()
                .and_then(|v| v.trim().parse::<u16>().ok())
        })
        .filter(|p| *p != 0)
}

/// rc.280 — process-lifetime TUN cache. The runtime builds its device per WS
/// SESSION (first netmap) and drops it when `run()` returns, which used to
/// REMOVE the Wintun adapter on every reconnect (wintun's close-of-created
/// removes) and re-create it seconds later — the ifIndex/NLA churn multiplier
/// on top of the per-create random GUID (fixed in rc.279), and the source of
/// the rc.209 "device installation mutex" race between a dying session's
/// release and the next session's create. Caching the `Arc` here keeps the
/// device alive across sessions: a reconnect with the same `(ip, netmask,
/// mtu)` reuses it (metric pin, derived v6, WFP guard, Private profile all
/// still in place); a changed tuple (re-IP / re-enroll) drops the old device
/// first, then builds fresh. The static itself is never dropped, so even a
/// clean process exit leaves the adapter installed — the next process opens
/// it by name or re-forms the same identity via the rc.279 stable GUID.
#[cfg(feature = "overlay-l3")]
static SYSTUN_CACHE: std::sync::Mutex<Option<CachedTun>> = std::sync::Mutex::new(None);

/// What a TUN was brought up for: its address, netmask and MTU.
#[cfg(feature = "overlay-l3")]
type TunParams = (std::net::Ipv4Addr, std::net::Ipv4Addr, u16);

/// A TUN kept for the life of the process, with what it was brought up for.
#[cfg(feature = "overlay-l3")]
type CachedTun = (TunParams, Arc<SystemTun>);

/// The cached device, where it was brought up for `params` and the OS still
/// has its interface (#5253): a runtime built on a deleted one ends at its
/// first read, and so does the next.
#[cfg(feature = "overlay-l3")]
fn reusable(cached: Option<&CachedTun>, params: TunParams) -> Option<Arc<SystemTun>> {
    cached
        .filter(|(built_for, dev)| *built_for == params && dev.is_alive())
        .map(|(_, dev)| dev.clone())
}

/// OS-TUN factory (`overlay-l3`). The agent is privileged, so the device +
/// routes come up directly in `SystemTun::up`. Kill-switch for the cache:
/// `overlay_tun_persist` / `ROOMLERD_OVERLAY_TUN_PERSIST`, default ON —
/// `0` restores the per-session create/remove cycle.
#[cfg(feature = "overlay-l3")]
fn systun_tun_factory() -> Option<TunFactory> {
    Some(Box::new(|ip, nm, mtu| {
        if !tunnel_core::env::flag("OVERLAY_TUN_PERSIST", true) {
            return SystemTun::up(ip, nm, mtu).map(|t| Arc::new(t) as Arc<dyn TunIo>);
        }
        let mut cache = SYSTUN_CACHE.lock().unwrap();
        if let Some(dev) = reusable(cache.as_ref(), (ip, nm, mtu)) {
            info!("overlay: reusing the process-lifetime TUN device (reconnect)");
            return Ok(dev as Arc<dyn TunIo>);
        }
        // Param change (re-IP) or dead device: release the old one BEFORE the
        // new create so the adapter's device-install lock frees up (the
        // rc.209 mutex retry inside `up` covers the release latency).
        *cache = None;
        let dev = Arc::new(SystemTun::up(ip, nm, mtu)?);
        *cache = Some(((ip, nm, mtu), dev.clone()));
        Ok(dev as Arc<dyn TunIo>)
    }))
}
#[cfg(not(feature = "overlay-l3"))]
fn systun_tun_factory() -> Option<TunFactory> {
    warn!(
        "overlay: OS-TUN mode requested but this build lacks `overlay-l3` \
         (set ROOMLERD_OVERLAY_NETSTACK_SOCKS for netstack mode); not joining"
    );
    None
}

/// #5343 — how long [`end_org`] waits for the runtime to end: it reverts its
/// NAT, its names and its resolver first, some of them with a program of the
/// system.
const RUNTIME_ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// #5343 — ends what an org holds of the network in this process, and returns
/// when it is free: its overlay runtime, then its interface and its SOCKS port.
/// The end of an org's loop calls it, whether another loop follows or none.
///
/// ⚠️ Only once the loop has ended, for that holds the runtime's channel too and
/// the runtime ends when the last holder lets go. Nothing is said to the server:
/// the device's row there and its address stay what they are.
pub async fn end_org(tenant: &str) {
    let slot = RUNTIME_SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tenant);
    if let Some(RuntimeSlot {
        lan_look,
        evt_tx,
        run,
        ..
    }) = slot
    {
        drop(lan_look);
        drop(evt_tx);
        if let Some(run) = run
            && tokio::time::timeout(RUNTIME_ENDS_WITHIN, run)
                .await
                .is_err()
        {
            warn!(
                org = %tenant,
                waited_secs = RUNTIME_ENDS_WITHIN.as_secs(),
                "overlay: the org's node runtime has not ended in time"
            );
        }
    }
    // Letting an interface go can wait for the system.
    let key = tenant.to_string();
    let fronts = tokio::task::spawn_blocking(move || release_org(&key)).await;
    for front in fronts.unwrap_or_default() {
        // Aborted: its listener closes when the task is dropped.
        let _ = front.await;
    }
}

/// Multi-org — release everything process-wide an org held: its per-org TUN
/// device claim, and the netstack surface if it owned that. The part of
/// [`end_org`] that holds a handle and no runtime.
///
/// Until it was called the address stayed up until the daemon restarted
/// (docs/multi-org.md §12). Harmless but untidy, and on a long-lived multi-org
/// host the litter accumulates.
///
/// No-op for anything the org never claimed (single-org daemons never
/// register), so it is safe to call unconditionally on teardown. Returns the
/// SOCKS fronts it aborted, as [`release_netstack`] does.
fn release_org(org_key: &str) -> Vec<tokio::task::JoinHandle<()>> {
    release_per_org_tun(org_key);
    release_netstack(org_key)
}

/// Hand this org's loopback SOCKS port back when its loop ends, so an org
/// configured onto the same port can take it on its next reconnect instead
/// of withholding forever.
///
/// #5343 — and its front with it, whose task this aborts and returns: the port
/// is free once that has ended. A front that stayed answered on the port for a
/// stack that was gone, and kept the port from the org that claimed it next.
#[cfg(feature = "overlay-netstack")]
fn release_netstack(org_key: &str) -> Vec<tokio::task::JoinHandle<()>> {
    let mut fronts = Vec::new();
    let mut ports = SOCKS_PORTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ports) = ports.as_mut() {
        let freed: Vec<u16> = ports
            .iter()
            .filter(|(_, o)| o.as_str() == org_key)
            .map(|(p, _)| *p)
            .collect();
        for p in freed {
            ports.remove(&p);
            if let Some(front) = socks_fronts().remove(&p) {
                front.abort();
                fronts.push(front);
            }
            if let Some(listening) = SOCKS_LISTENING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                listening.remove(&p);
            }
            info!(org = %org_key, port = p,
                "overlay netstack: released the org's loopback SOCKS port");
        }
    }
    drop(ports);
    // The stack is gone with the runtime: `roomler ping` says so.
    if let Some(handles) = NS_HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        && let Some(handle) = handles.get(org_key)
    {
        handle.send_replace(None);
    }
    fronts
}
#[cfg(not(feature = "overlay-netstack"))]
fn release_netstack(_org_key: &str) -> Vec<tokio::task::JoinHandle<()>> {
    Vec::new()
}

/// Multi-org v2 — per-org TUN devices, keyed by tenant. Same process-lifetime
/// reuse contract as [`SYSTUN_CACHE`] (incl. the `overlay_tun_persist` kill
/// switch), one entry per org. Dropping an entry releases the process's
/// device handle; the ADAPTER persists by design (stable per-org GUID —
/// explicit org removal owns real deletion, never a loop end, so an ESET-y
/// host never sees device churn on reconnects).
#[cfg(feature = "overlay-l3")]
static ORG_TUN_CACHE: std::sync::Mutex<Option<std::collections::BTreeMap<String, CachedTun>>> =
    std::sync::Mutex::new(None);

/// Multi-org v2 — a per-org adapter name that FITS the OS limit. Linux caps
/// interface names at `IFNAMSIZ-1` = 15 usable chars, and the base `IF_NAME`
/// differs per platform (`roomler` on Windows = 7, `roomler0` on Linux = 8),
/// so the naive `roomler0-<7hex>` (16) overflows on Linux and the kernel
/// rejects it — the secondary org's TUN never comes up. The tenant suffix is
/// truncated to whatever fits after `<IF_NAME>-`: Windows keeps 7 hex
/// (`roomler-6a712a5`), Linux keeps 6 (`roomler0-6a712a`). Deterministic per
/// (machine, org) — the suffix is a stable tenant-id prefix, and the FULL
/// tenant still drives the distinct per-org GUID, so a 6-hex-prefix clash
/// (negligible for a machine's handful of orgs) can't alias two devices.
fn per_org_ifname(if_name: &str, org_key: &str) -> String {
    const MAX_IFNAME: usize = 15; // IFNAMSIZ - 1 (Linux); Windows aliases allow more
    let max_suffix = MAX_IFNAME.saturating_sub(if_name.len() + 1);
    let short = &org_key[..org_key.len().min(max_suffix)];
    format!("{if_name}-{short}")
}

/// Multi-org v2 — the per-org twin of [`systun_tun_factory`]: this org gets
/// its OWN adapter with its own name, stable per-org GUID, and a derived-ULA
/// on-link NARROWED to its block (`96 + v4_plen`), so N adapters hold
/// nested-or-disjoint v6 prefixes and longest-prefix picks the right one.
///
/// Naming: the primary KEEPS the legacy `IF_NAME` (`roomler` / `roomler0`) +
/// GUID (no adapter churn on the mode flip); a secondary is
/// [`per_org_ifname`] (length-clamped for Linux IFNAMSIZ) with a stable
/// per-org GUID. The primary's on-link is narrowed too: its whole-/96 would
/// otherwise cover every sibling's embedded ULA range.
#[cfg(feature = "overlay-l3")]
fn per_org_systun_factory(org_key: String, is_primary: bool) -> Option<TunFactory> {
    use tunnel_core::overlay::tun::{IF_NAME, TunOptions, org_tun_guid};
    Some(Box::new(move |ip, nm, mtu| {
        let plen = u32::from(nm).count_ones() as u8;
        let mut opts = TunOptions::legacy(ip, nm, mtu);
        opts.v6_onlink_plen = 96 + plen;
        if !is_primary {
            opts.name = per_org_ifname(IF_NAME, &org_key);
            opts.guid = org_tun_guid(&org_key);
        }
        if !tunnel_core::env::flag("OVERLAY_TUN_PERSIST", true) {
            return SystemTun::up_with(opts).map(|t| Arc::new(t) as Arc<dyn TunIo>);
        }
        let mut cache = ORG_TUN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = cache.get_or_insert_with(Default::default);
        if let Some(dev) = reusable(map.get(&org_key), (ip, nm, mtu)) {
            info!(org = %org_key, "overlay: reusing this org's process-lifetime TUN device (reconnect)");
            return Ok(dev as Arc<dyn TunIo>);
        }
        // Param change (re-IP) or dead device: release the old handle BEFORE
        // the new create (frees the adapter's device-install lock; the
        // rc.209 retry inside `up_with` covers the release latency).
        map.remove(&org_key);
        let dev = Arc::new(SystemTun::up_with(opts)?);
        map.insert(org_key.clone(), ((ip, nm, mtu), dev.clone()));
        info!(org = %org_key, primary = is_primary, "overlay: per-org TUN device up");
        Ok(dev as Arc<dyn TunIo>)
    }))
}
#[cfg(not(feature = "overlay-l3"))]
fn per_org_systun_factory(_org_key: String, _is_primary: bool) -> Option<TunFactory> {
    warn!("overlay: a per-org adapter requires an `overlay-l3` build; not joining");
    None
}

/// Drop an org's per-org device HANDLE when its loop ends for good. The
/// adapter itself persists (stable GUID re-binds it next start); explicit
/// org removal owns real deletion.
#[cfg(feature = "overlay-l3")]
fn release_per_org_tun(org_key: &str) {
    let mut cache = ORG_TUN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = cache.as_mut()
        && map.remove(org_key).is_some()
    {
        info!(org = %org_key, "overlay: released the org's per-org TUN handle (adapter persists)");
    }
}
#[cfg(not(feature = "overlay-l3"))]
fn release_per_org_tun(_org_key: &str) {}

/// Multi-org — one netstack handle channel PER ORG.
///
/// This used to be a single `OnceLock` channel, and that was the bug: the
/// SOCKS front and the `roomler ping` backend both read it, so a second org
/// publishing its stack did not join the mesh twice — it REPLACED the first
/// org's stack underneath a front that kept answering on the same port, and
/// a caller dialing for org A was silently routed by org B.
///
/// Keyed by org (the tenant id), so each org's front and pinger read their
/// OWN stack. Created on first use per org and reused across that org's
/// reconnects, which is what keeps the front alive between sessions.
#[cfg(feature = "overlay-netstack")]
#[allow(clippy::type_complexity)]
static NS_HANDLES: std::sync::Mutex<
    Option<
        std::collections::BTreeMap<
            String,
            watch::Sender<Option<tunnel_core::overlay::netstack::NetstackHandle>>,
        >,
    >,
> = std::sync::Mutex::new(None);

#[cfg(feature = "overlay-netstack")]
fn ns_handle_tx(
    org_key: &str,
) -> watch::Sender<Option<tunnel_core::overlay::netstack::NetstackHandle>> {
    let mut map = NS_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_with(Default::default)
        .entry(org_key.to_string())
        .or_insert_with(|| watch::channel(None).0)
        .clone()
}

/// Which org holds each loopback SOCKS port.
///
/// The per-org split removes the shared-stack hazard but not this one: a
/// port is a single TCP listener, so two orgs configured onto the same one
/// still genuinely conflict. First org in binds it; a second withholds its
/// overlay with an actionable message rather than taking a front that
/// answers for someone else. Released when its owner's loop ends.
#[cfg(feature = "overlay-netstack")]
static SOCKS_PORTS: std::sync::Mutex<Option<std::collections::BTreeMap<u16, String>>> =
    std::sync::Mutex::new(None);

/// Claim `port` for `org_key`. `false` ⇒ another org already holds it.
/// Re-claiming by the owner is a no-op, which is what every reconnect does.
#[cfg(feature = "overlay-netstack")]
fn claim_socks_port(org_key: &str, port: u16) -> bool {
    let mut map = SOCKS_PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(Default::default);
    match map.get(&port) {
        Some(cur) => cur == org_key,
        None => {
            map.insert(port, org_key.to_string());
            true
        }
    }
}

/// Netstack factory (`overlay-netstack`): each (re)connect builds a fresh
/// userspace stack for THIS org and publishes its handle to that org's
/// channel, so its loopback SOCKS front (bound once per port) outlives
/// reconnects without rebinding.
///
/// `None` when another org already holds `socks_port` — see
/// [`claim_socks_port`].
#[cfg(feature = "overlay-netstack")]
fn netstack_tun_factory(
    socks_port: u16,
    view_rx: watch::Receiver<OverlayView>,
    org_key: &str,
) -> Option<TunFactory> {
    use tunnel_core::overlay::netstack::Netstack;
    use tunnel_core::overlay::netstack_socks::serve_socks5;

    if !claim_socks_port(org_key, socks_port) {
        warn!(
            org = %org_key, port = socks_port,
            "overlay netstack: another organization already serves this loopback SOCKS \
             port. This org joins no mesh until it gets its own — set \
             `netstack_socks_port` on its [[orgs]] entry, or give both orgs an OS \
             TUN of their own with `overlay_multi_org`."
        );
        return None;
    }

    let handle_tx = ns_handle_tx(org_key);

    // Bind this org's front exactly once — a repeat call for the same port
    // is a reconnect, and the running front is already subscribed to the
    // org's channel.
    socks_fronts().entry(socks_port).or_insert_with(|| {
        let handle_rx = handle_tx.subscribe();
        let org = org_key.to_string();
        tokio::spawn(async move {
            let l = bind_socks_front(socks_port, &org, SOCKS_BIND_FIRST_WAIT, SOCKS_BIND_MAX_WAIT)
                .await;
            serve_socks5(handle_rx, view_rx, l).await;
        })
    });

    let org = org_key.to_string();
    Some(Box::new(move |ip, nm, mtu| {
        let ns = Netstack::start(ip, netmask_to_prefix(nm), mtu);
        let _ = handle_tx.send(Some(ns.handle.clone()));
        let socks_front = if socks_front_listening(socks_port) {
            "listening"
        } else {
            "not bound yet"
        };
        info!(%ip, socks_port, socks_front, %org, "overlay netstack: userspace stack up (OS-free)");
        Ok(ns.tun as Arc<dyn TunIo>)
    }))
}

/// The SOCKS front's task of each port, from its first bind attempt on, so a
/// reconnect never starts a second one. [`release_netstack`] ends it (#5343).
#[cfg(feature = "overlay-netstack")]
static SOCKS_FRONTS: std::sync::Mutex<
    std::collections::BTreeMap<u16, tokio::task::JoinHandle<()>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "overlay-netstack")]
fn socks_fronts()
-> std::sync::MutexGuard<'static, std::collections::BTreeMap<u16, tokio::task::JoinHandle<()>>> {
    SOCKS_FRONTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ports whose SOCKS front is LISTENING. [`SOCKS_FRONTS`] holds a port from
/// the moment its task starts trying; this one only once the bind succeeded.
#[cfg(feature = "overlay-netstack")]
static SOCKS_LISTENING: std::sync::Mutex<Option<std::collections::BTreeSet<u16>>> =
    std::sync::Mutex::new(None);

#[cfg(feature = "overlay-netstack")]
fn socks_front_listening(port: u16) -> bool {
    let set = SOCKS_LISTENING.lock().unwrap_or_else(|e| e.into_inner());
    set.as_ref().is_some_and(|s| s.contains(&port))
}

/// #2836 — the SOCKS front's wait after a failed bind, doubling up to
/// [`SOCKS_BIND_MAX_WAIT`].
#[cfg(feature = "overlay-netstack")]
const SOCKS_BIND_FIRST_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(feature = "overlay-netstack")]
const SOCKS_BIND_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// At the cap, a WARN every 10 attempts is one every 5 minutes.
#[cfg(feature = "overlay-netstack")]
const SOCKS_BIND_WARN_EVERY: u32 = 10;

/// #2836 — bind an org's loopback SOCKS front, waiting out a busy port.
///
/// A front is bound once per port for the life of the process, so this used
/// to be ONE attempt: a busy port left the org with no front until the next
/// daemon restart, while every reconnect skipped the bind and the stack
/// logged itself up on a port nothing listened on.
///
/// A busy port is usually transient. Measured on a Windows laptop across a
/// self-update: the post-install watcher, spawned by the old daemon and
/// outliving it by design, held the old front's socket 0.8 s past the new
/// daemon's one attempt. It had inherited that socket — mio before 1.2.1
/// created inheritable sockets on Windows — so this retry is the second
/// half of that fix, and covers whatever else holds a port for a while.
#[cfg(feature = "overlay-netstack")]
async fn bind_socks_front(
    port: u16,
    org: &str,
    first_wait: std::time::Duration,
    max_wait: std::time::Duration,
) -> tokio::net::TcpListener {
    let mut wait = first_wait;
    let mut attempt: u32 = 1;
    loop {
        match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
            Ok(l) => {
                if attempt == 1 {
                    info!(port, %org, "overlay netstack: SOCKS5 front on 127.0.0.1");
                } else {
                    info!(
                        port, %org, attempt,
                        "overlay netstack: SOCKS5 front on 127.0.0.1 (the port came free)"
                    );
                }
                SOCKS_LISTENING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert_with(Default::default)
                    .insert(port);
                return l;
            }
            Err(e) => {
                if attempt == 1 || attempt.is_multiple_of(SOCKS_BIND_WARN_EVERY) {
                    warn!(
                        port, %org, attempt, error = %e, retry_in_ms = wait.as_millis() as u64,
                        "overlay netstack: SOCKS bind failed; the org has no SOCKS front \
                         until it binds, retrying"
                    );
                } else {
                    tracing::debug!(
                        port, %org, attempt, error = %e,
                        "overlay netstack: SOCKS bind failed, retrying"
                    );
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(max_wait);
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

/// The netstack ICMP backend for the `roomler ping` LocalAPI verb, watching the
/// shared handle channel. `None` unless this node is in netstack mode
/// (`ROOMLERD_OVERLAY_NETSTACK_SOCKS` set) — an OS-TUN node has no OS-free
/// ICMP path (the OS `ping` works there).
#[cfg(feature = "overlay-netstack")]
pub fn netstack_pinger(
    cfg: &AgentConfig,
) -> Option<Arc<dyn crate::localapi_state::NetstackPinger>> {
    use std::net::IpAddr;
    use std::time::Duration;
    use tunnel_core::overlay::netstack::NetstackHandle;

    // Only meaningful in netstack mode; `?` short-circuits to `None`
    // otherwise. Scoped to THIS config's org: `roomler ping` is a
    // process-wide verb, so it answers for the primary — a secondary's
    // stack is reachable through that org's own SOCKS front.
    netstack_socks_port(cfg)?;

    struct NsPinger {
        handle: watch::Receiver<Option<NetstackHandle>>,
    }
    #[async_trait::async_trait]
    impl crate::localapi_state::NetstackPinger for NsPinger {
        async fn ping(&self, dst: IpAddr, timeout: Duration) -> Result<Duration, String> {
            let handle = self
                .handle
                .borrow()
                .clone()
                .ok_or_else(|| "netstack not up yet (mesh not joined)".to_string())?;
            handle.ping(dst, timeout).await.map_err(|e| e.to_string())
        }
    }

    Some(Arc::new(NsPinger {
        handle: ns_handle_tx(&cfg.tenant_id).subscribe(),
    }))
}
#[cfg(not(feature = "overlay-netstack"))]
fn netstack_tun_factory(
    _socks_port: u16,
    _view_rx: watch::Receiver<OverlayView>,
    _org_key: &str,
) -> Option<TunFactory> {
    warn!(
        "overlay: netstack mode requested (ROOMLERD_OVERLAY_NETSTACK_SOCKS set) \
         but this build lacks `overlay-netstack`; not joining"
    );
    None
}

/// IPv4 netmask → prefix length (count of leading one-bits).
#[cfg(feature = "overlay-netstack")]
pub(crate) fn netmask_to_prefix(nm: std::net::Ipv4Addr) -> u8 {
    u32::from(nm).count_ones() as u8
}

/// Forward an `rc:overlay.*` `ServerMsg` to the runtime. Returns the
/// message untouched if it isn't an overlay message, so the caller's
/// normal dispatch handles everything else.
pub fn intercept(
    evt_tx: &mpsc::Sender<OverlayEvent>,
    msg: ServerMsg,
    is_primary: bool,
) -> Option<ServerMsg> {
    let evt = match msg {
        ServerMsg::OverlayNetmap {
            self_ip,
            network,
            peers,
            ..
        } => OverlayEvent::Netmap {
            self_ip,
            network,
            peers,
        },
        ServerMsg::OverlayNetmapDelta {
            upserts, removes, ..
        } => OverlayEvent::NetmapDelta { upserts, removes },
        // FR-47 — the server could not complete our join and said why.
        //
        // Logged at ERROR and consumed here rather than forwarded as an
        // `OverlayEvent`: there is no runtime to tell, because the runtime is
        // exactly what never came up. Before this frame existed the same
        // situation produced NOTHING on this host — the daemon simply waited
        // on a netmap forever, which is indistinguishable from a slow server.
        //
        // Deliberately not retried here even when `is_retryable()`: the
        // signalling loop already reconnects on its own ladder, and a retry
        // at this layer would race it. The flag is carried for the operator
        // and for whoever adds a backoff decision later.
        ServerMsg::OverlayJoinRefused { reason, detail } => {
            tracing::error!(
                ?reason,
                %detail,
                retryable = reason.is_retryable(),
                "overlay: the server REFUSED our join — this node has no overlay \
                 address and will not appear in the mesh"
            );
            record_join_refusal(reason, &detail);
            return None;
        }
        ServerMsg::OverlayRelayGrant {
            ice_servers,
            peer_node_id,
            pair_key,
        } => OverlayEvent::RelayGrant {
            peer_node_id,
            ice_servers,
            pair_key,
        },
        // C4 stage 1 — pair-less creds for the standing warm allocation
        // (the reply to the runtime's own warm_relay_request).
        ServerMsg::OverlayWarmRelayGrant { ice_servers } => {
            OverlayEvent::WarmRelayGrant { ice_servers }
        }
        // P7 — server-pushed per-pair DERP escalation (corp TURN churn).
        ServerMsg::OverlayForceDerp {
            peer_node_id,
            ttl_ms,
            derp_url,
        } => OverlayEvent::ForceDerp {
            peer_node_id,
            ttl_ms,
            derp_url,
        },
        // FR-19 P4b — org-relay frames. PRIMARY org only: serving and use are
        // host-global, and a secondary org's WS must not be able to install a
        // session onto the device owner's listener — the `rc:agent.update`
        // trust line. The server refuses these for a secondary-org node
        // already; this is the device's own half of that rule.
        ServerMsg::OverlayRelaySession { .. }
        | ServerMsg::OverlayRelayServe { .. }
        | ServerMsg::OverlayRelayRevoke { .. }
            if !is_primary =>
        {
            warn!("overlay: org-relay frame on a secondary org's WS; dropped");
            return None;
        }
        ServerMsg::OverlayRelaySession {
            vni,
            generation,
            peer_node_id,
            relay_node_id,
            relay_endpoints,
            bind_secret,
            bind_secs,
            max_lifetime_secs,
        } => OverlayEvent::OrgRelaySession {
            vni,
            generation,
            peer_node_id,
            relay_node_id,
            relay_endpoints,
            bind_secret,
            bind_secs,
            max_lifetime_secs,
        },
        // The RELAY's copy: install into this node's relay server, if it is
        // serving. Never reaches the member runtime.
        ServerMsg::OverlayRelayServe {
            vni,
            generation,
            members,
            bind_secs,
            idle_secs,
            max_lifetime_secs,
        } => {
            crate::relay_server::install_from_wire(
                vni,
                generation,
                &members,
                bind_secs,
                idle_secs,
                max_lifetime_secs,
            );
            return None;
        }
        // A revoke reaches BOTH halves: the relay server drops the session if
        // it holds it, and the member runtime tears its carrier down.
        ServerMsg::OverlayRelayRevoke { vni } => {
            crate::relay_server::revoke_from_wire(vni);
            OverlayEvent::OrgRelayRevoke { vni }
        }
        other => return Some(other),
    };
    if evt_tx.try_send(evt).is_err() {
        warn!("overlay: event channel full/closed; dropping a netmap update");
    }
    None
}

/// The derived-port layout is split across two crates (agent-core computes,
/// tunnel-core binds) with NO direct dependency — this lock keeps the two
/// halves arithmetically consistent, or the sibling de-confliction silently
/// re-collides.
#[cfg(test)]
mod exit_server_ips_tests {
    use super::{exit_server_ips, exit_server_names};
    use tunnel_core::ctl_dns;

    /// FR-171 — the exemption list has the address that the control connection stands
    /// on, at whatever port the server is: by the port its name is dialled with, not by
    /// 443. `.invalid` has no address (RFC 2606), so nothing else can fill the list.
    #[tokio::test]
    async fn the_list_has_the_address_the_connection_stands_on() {
        const HOST: &str = "server.t171exit.invalid:8443";
        let stands_on = "192.0.2.17:8443".parse().unwrap();
        ctl_dns::reached(HOST, stands_on);
        let mut cfg = crate::config::test_fixture();
        cfg.server_url = format!("https://{HOST}");
        cfg.ws_url = None;
        assert!(exit_server_ips(&cfg).await.is_empty(), "no exit node");
        assert!(exit_server_names(&cfg).is_empty(), "no exit node");
        cfg.overlay_exit_node = Some("exit".into());
        assert_eq!(exit_server_ips(&cfg).await, [stands_on.ip()]);
        // And from there it follows the name, by the same host and port.
        assert_eq!(exit_server_names(&cfg), [HOST]);

        // A connection that goes to another host than the rest: both are on the list.
        let other = "192.0.2.18:443".parse().unwrap();
        ctl_dns::reached("ws.t171exit.invalid:443", other);
        cfg.ws_url = Some("wss://ws.t171exit.invalid/ws".into());
        let mut both = exit_server_ips(&cfg).await;
        both.sort();
        assert_eq!(both, [stands_on.ip(), other.ip()]);
        assert_eq!(exit_server_names(&cfg), ["ws.t171exit.invalid:443", HOST]);
    }
}

#[cfg(test)]
mod derived_port_layout_lock {
    #[test]
    fn agent_core_layout_matches_tunnel_core() {
        use roomler_node_core::config as c;
        use tunnel_core::overlay::direct as d;
        assert_eq!(c::DERIVED_PORT_BASE, u32::from(d::DEFAULT_DIRECT_PORT));
        assert_eq!(c::DERIVED_PORT_STRIDE, u32::from(d::DIRECT_PORT_BAND));
        // Every derived slot's WALK band must end before the public-dial
        // offset begins, and the highest base must clear the global cap.
        assert!(
            c::DERIVED_PORT_SLOTS * c::DERIVED_PORT_STRIDE <= u32::from(d::PUBLIC_DIAL_PORT_OFFSET),
            "a derived direct band would overlap another slot's public band"
        );
        // The band-2 jump must clear the WHOLE primary layout (direct
        // region + public region), or band-2 direct binds would land
        // inside primary public bands.
        assert!(
            u32::from(d::SECOND_BAND_OFFSET)
                >= u32::from(d::PUBLIC_DIAL_PORT_OFFSET)
                    + c::DERIVED_PORT_SLOTS * c::DERIVED_PORT_STRIDE,
            "band 2 would overlap the primary public region"
        );
        let max_base = c::DERIVED_PORT_BASE + (c::DERIVED_PORT_SLOTS - 1) * c::DERIVED_PORT_STRIDE;
        assert!(max_base <= u32::from(d::MAX_DIRECT_PORT_BASE));
    }
}

#[cfg(test)]
mod ifname_tests {
    use super::per_org_ifname;

    /// The per-org adapter name must never exceed Linux's 15-char IFNAMSIZ
    /// limit — the bug the fleet-host-2 canary caught: `roomler0-<7hex>` = 16.
    #[test]
    fn per_org_ifname_fits_ifnamsiz_on_every_platform() {
        let tenant = "6a712a572ceed780ac1ccbce";
        // Linux base "roomler0" (8): 15 - 9 = 6-hex suffix → 15 total.
        let linux = per_org_ifname("roomler0", tenant);
        assert_eq!(linux, "roomler0-6a712a");
        assert!(linux.len() <= 15, "linux name too long: {linux}");
        // Windows base "roomler" (7): 15 - 8 = 7-hex suffix → 15 total
        // (unchanged from the pre-fix Windows behavior, which already fit).
        let win = per_org_ifname("roomler", tenant);
        assert_eq!(win, "roomler-6a712a5");
        assert!(win.len() <= 15, "windows name too long: {win}");
        // A short org key never overflows and keeps its full suffix.
        assert_eq!(per_org_ifname("roomler0", "abc"), "roomler0-abc");
        // Distinct tenants that share a 6-hex prefix would clash on NAME —
        // acceptable (the full-tenant GUID still differs), and real fleet
        // tenants (grox 69a1…, jovanov 6a71…) don't even share the first char.
        assert_ne!(
            per_org_ifname("roomler0", "69a1dbbad2000f26adc875ce"),
            per_org_ifname("roomler0", "6a712a572ceed780ac1ccbce")
        );
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::RuntimeFingerprint;

    fn base() -> RuntimeFingerprint {
        RuntimeFingerprint {
            wg_public_key: "pk".into(),
            netstack_port: None,
            advertised_routes: vec!["10.0.0.0/24".into()],
            exit_node: None,
            tenant_id: "t1".into(),
            server_url: "https://roomler.ai".into(),
        }
    }

    /// R4 — a difference in any process-immutable field is a fresh runtime.
    /// The LAN addresses are none of them (#3471): a roam re-attaches, and the
    /// runtime binds its sockets anew in place.
    #[test]
    fn a_changed_immutable_field_is_another_fingerprint() {
        let a = base();
        for mutate in [
            |f: &mut RuntimeFingerprint| f.wg_public_key = "other".into(),
            |f: &mut RuntimeFingerprint| f.netstack_port = Some(1080),
            |f: &mut RuntimeFingerprint| f.advertised_routes = vec![],
            |f: &mut RuntimeFingerprint| f.exit_node = Some("exit".into()),
            |f: &mut RuntimeFingerprint| f.tenant_id = "t2".into(),
            |f: &mut RuntimeFingerprint| f.server_url = "https://other".into(),
        ] {
            let mut m = base();
            mutate(&mut m);
            assert!(a != m, "an immutable-field change must force a respawn");
        }
    }
}

#[cfg(all(test, feature = "overlay-netstack"))]
mod netstack_claim_tests {
    use super::{claim_socks_port, ns_handle_tx, release_netstack};

    /// Each org gets its OWN netstack handle channel.
    ///
    /// This was one shared channel, and that was the bug: a second org
    /// publishing its stack did not join twice, it REPLACED the first org's
    /// under a SOCKS front that kept answering on the same port, so a caller
    /// dialing for org A was routed by org B.
    #[test]
    fn every_org_reads_its_own_stack() {
        let a = ns_handle_tx("org-a");
        let b = ns_handle_tx("org-b");
        assert!(
            !a.same_channel(&b),
            "two orgs must never share a stack handle"
        );
        assert!(
            a.same_channel(&ns_handle_tx("org-a")),
            "an org's channel survives its reconnects — the front stays subscribed"
        );
    }

    /// A loopback SOCKS port is one TCP listener, so it still has exactly
    /// one owner even though the stacks are now separate.
    #[test]
    fn a_socks_port_still_has_exactly_one_owner() {
        // Serialized in ONE test on purpose: the claim map is process-global,
        // so separate #[test] fns would race each other. Ports are unique to
        // this test for the same reason.
        assert!(claim_socks_port("org-a", 41080), "first org in binds it");
        assert!(
            claim_socks_port("org-a", 41080),
            "re-claim by the owner is a no-op — every reconnect does this"
        );
        assert!(
            !claim_socks_port("org-b", 41080),
            "a second org on the same port is refused, not served"
        );

        // Different ports are the whole point: both orgs get a mesh.
        assert!(
            claim_socks_port("org-b", 41081),
            "its own port is always available"
        );

        // Releasing frees only the leaver's ports.
        release_netstack("org-b");
        assert!(
            !claim_socks_port("org-c", 41080),
            "org-a still holds its own"
        );
        assert!(claim_socks_port("org-c", 41081), "org-b's is free again");

        release_netstack("org-a");
        release_netstack("org-c");
    }
}

#[cfg(all(test, feature = "overlay-netstack"))]
mod netstack_front_bind_tests {
    use super::{bind_socks_front, socks_front_listening};
    use std::time::Duration;

    /// #2836 — a busy port is waited out, not given up on.
    ///
    /// The front used to make ONE bind attempt for the life of the process,
    /// so a port that something else still held for a second at daemon start
    /// left the org with no SOCKS front until the next restart.
    #[tokio::test]
    async fn a_busy_port_is_waited_out_not_given_up_on() {
        // Hold a port the way the old daemon's inherited socket did.
        let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind a holder");
        let port = holder.local_addr().expect("the holder's address").port();

        let front = tokio::spawn(bind_socks_front(
            port,
            "org-2836",
            Duration::from_millis(20),
            Duration::from_millis(80),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !front.is_finished(),
            "the front must still be trying while the port is held"
        );
        assert!(
            !socks_front_listening(port),
            "and must not claim to listen while it is held"
        );

        drop(holder);
        let l = tokio::time::timeout(Duration::from_secs(5), front)
            .await
            .expect("the front binds within a few retries of the port coming free")
            .expect("the bind task does not panic");
        assert_eq!(l.local_addr().expect("the front's address").port(), port);
        assert!(socks_front_listening(port), "and then says it is listening");
    }

    /// #5343 — the port is free when its org has ended: nobody answers on it, and the
    /// next org that names it gets a front of its own, on its own stack. The front used
    /// to stay for the life of the process, on the stack of the org that had left.
    #[tokio::test]
    async fn the_end_of_an_org_frees_its_socks_port() {
        use super::{OverlayView, end_org, netstack_tun_factory, watch};
        let port = {
            let any = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
            any.local_addr().expect("its address").port()
        };
        let (view, _) = watch::channel(OverlayView::default());
        let answers = || tokio::net::TcpStream::connect(("127.0.0.1", port));
        let listening = async || {
            for _ in 0..500 {
                if socks_front_listening(port) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        };
        for (org, other) in [("t-5343-a", "t-5343-b"), ("t-5343-b", "t-5343-a")] {
            assert!(netstack_tun_factory(port, view.subscribe(), org).is_some());
            assert!(listening().await, "{org}");
            answers().await.expect("the front");
            assert!(
                netstack_tun_factory(port, view.subscribe(), other).is_none(),
                "one org a port"
            );
            end_org(org).await;
            assert!(!socks_front_listening(port), "{org}");
            assert!(
                answers().await.is_err(),
                "{org} left, and its front with it"
            );
        }
    }
}

/// #2836 — a child process never holds a socket this daemon opened.
///
/// mio before 1.2.1 created Windows sockets with a plain `socket()`, which is
/// inheritable, and std's `Command` always spawns with `bInheritHandles =
/// TRUE`: every child got a copy of every socket open at spawn time, and with
/// it the port. The post-install watcher outlives the daemon by design, so it
/// held the old SOCKS front's port into the new daemon's start. mio 1.2.1 sets
/// `WSA_FLAG_NO_HANDLE_INHERIT`. This locks the flag on what the daemon opens
/// (tokio TCP and UDP), and the behaviour that matters: with a child alive, a
/// port the daemon closed is free again.
#[cfg(all(test, windows))]
mod socket_inherit_tests {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};

    #[tokio::test]
    async fn a_child_never_holds_a_daemon_socket() {
        let tcp = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind a tokio TCP listener");
        let udp = tokio::net::UdpSocket::bind(("127.0.0.1", 0))
            .await
            .expect("bind a tokio UDP socket");
        for (what, raw) in [
            ("a tokio TCP listener", tcp.as_raw_socket()),
            ("a tokio UDP socket", udp.as_raw_socket()),
        ] {
            let mut flags = 0u32;
            // SAFETY: `raw` is a socket this test owns and keeps open across
            // the call; a SOCKET is a kernel handle.
            let ok = unsafe { GetHandleInformation(raw as HANDLE, &mut flags) };
            assert_ne!(ok, 0, "GetHandleInformation failed for {what}");
            assert_eq!(
                flags & HANDLE_FLAG_INHERIT,
                0,
                "{what} is inheritable: every child spawned while it is open holds its port"
            );
        }

        let port = tcp.local_addr().expect("the listener's address").port();
        let mut child = std::process::Command::new("ping")
            .args(["-n", "5", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn a child while the listener is open");
        drop(tcp);
        let rebind = std::net::TcpListener::bind(("127.0.0.1", port));
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            rebind.is_ok(),
            "a child spawned while the daemon listened still holds the port: {:?}",
            rebind.err()
        );
    }
}

/// The overlay TUN against a real Linux kernel: a device the daemon brings
/// up is close-on-exec, so no program the daemon starts holds it.
///
/// Creating a TUN needs `CAP_NET_ADMIN`, hence root and the
/// `ROOMLER_TUN_KERNEL_TEST=1` opt-in (CI's "Overlay TUN against real kernel
/// networking" step). Anywhere else the test says by name that it skipped.
#[cfg(all(test, target_os = "linux", feature = "overlay-l3"))]
mod tun_kernel_tests {
    use super::reusable;
    use std::net::Ipv4Addr;
    use std::os::fd::RawFd;
    use std::sync::Arc;
    use tunnel_core::overlay::tun::{SystemTun, TunIo, TunOptions};

    const NAME: &str = "tun_kernel_tests::the_overlay_tun_reaches_no_child";

    /// The descriptors `pid` holds on the TUN clone device.
    fn tun_fds(pid: &str) -> Vec<RawFd> {
        let dir = format!("/proc/{pid}/fd");
        let mut fds = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{dir}: {e}")) {
            let entry = entry.expect("a /proc fd entry");
            let is_tun = std::fs::read_link(entry.path())
                .map(|t| t == std::path::Path::new("/dev/net/tun"))
                .unwrap_or(false);
            if is_tun && let Ok(fd) = entry.file_name().to_string_lossy().parse() {
                fds.push(fd);
            }
        }
        fds
    }

    #[tokio::test]
    async fn the_overlay_tun_reaches_no_child() {
        if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
            eprintln!("SKIPPED {NAME}: set ROOMLER_TUN_KERNEL_TEST=1 and run as root");
            return;
        }
        let mut opts = TunOptions::legacy(
            Ipv4Addr::new(100, 127, 250, 1),
            Ipv4Addr::new(255, 255, 255, 0),
            1280,
        );
        opts.name = "rltest-cloexec".into();
        let tun = match SystemTun::up_with(opts) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("SKIPPED {NAME}: no TUN can be created here ({e})");
                return;
            }
        };

        let ours = tun_fds("self");
        assert!(!ours.is_empty(), "the bring-up holds no /dev/net/tun");
        for fd in &ours {
            // SAFETY: F_GETFD on a descriptor the device owns.
            let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
            assert!(
                flags >= 0 && flags & libc::FD_CLOEXEC != 0,
                "TUN fd {fd} is not close-on-exec (flags {flags:#x})"
            );
        }

        // A program started with no sweep of its own.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a plain child");
        let held = tun_fds(&child.id().to_string());
        let _ = child.kill();
        let _ = child.wait();
        assert!(held.is_empty(), "a plain child holds the TUN at {held:?}");

        // A command through the exec engine, as Fleet RPC and SSH run one.
        let req = crate::exec::ExecRequest {
            request_id: "tun-kernel".into(),
            shell: String::new(),
            command: "ls -l /proc/self/fd".into(),
            timeout_ms: 30_000,
            max_output_bytes: 0,
            cwd: None,
            caller: "test".into(),
            run_as: crate::exec::RunAs::Daemon,
            start_in_home: false,
            session_owned: false,
        };
        let out = crate::exec::ExecEngine::new()
            .run(req, &crate::exec::Redactor::default())
            .await;
        assert_eq!(out.error, None, "stderr was: {}", out.stderr);
        assert!(
            !out.stdout.contains("/dev/net/tun"),
            "a command holds the TUN:\n{}",
            out.stdout
        );
        drop(tun);
    }

    fn ip(args: &[&str]) {
        let done = std::process::Command::new("ip")
            .args(args)
            .status()
            .expect("ip runs");
        assert!(done.success(), "ip {args:?}: {done}");
    }

    /// Reads as the overlay runtime does, until the device ends.
    fn read_to_its_end(tun: Arc<SystemTun>) -> tokio::task::JoinHandle<std::io::Error> {
        tokio::spawn(async move {
            loop {
                if let Err(e) = tun.read_packet().await {
                    return e;
                }
            }
        })
    }

    /// #5253 — an interface deleted under the daemon (`ip link del`) ends the
    /// read that waits on it, and its device is not handed to the runtime that
    /// follows. The other org's device, and one whose link is only down, are
    /// left alone.
    #[tokio::test]
    async fn a_deleted_tun_ends_its_read_and_is_not_used_again() {
        const NAME: &str = "tun_kernel_tests::a_deleted_tun_ends_its_read_and_is_not_used_again";
        if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
            eprintln!("SKIPPED {NAME}: set ROOMLER_TUN_KERNEL_TEST=1 and run as root");
            return;
        }
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let up = |name: &str, addr: Ipv4Addr| {
            let mut opts = TunOptions::legacy(addr, mask, 1280);
            opts.name = name.into();
            SystemTun::up_with(opts).map(Arc::new)
        };
        let (gone_ip, kept_ip) = (
            Ipv4Addr::new(100, 127, 251, 1),
            Ipv4Addr::new(100, 127, 252, 1),
        );
        let gone = match up("rltest-gone", gone_ip) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("SKIPPED {NAME}: no TUN can be created here ({e})");
                return;
            }
        };
        let kept = up("rltest-kept", kept_ip).expect("the second org's TUN");
        let gone_read = read_to_its_end(gone.clone());
        let kept_read = read_to_its_end(kept.clone());
        let cached = ((gone_ip, mask, 1280), gone.clone());
        let same = |dev: Option<Arc<SystemTun>>| dev.is_some_and(|d| Arc::ptr_eq(&d, &gone));

        // Down and up again: the same device, still read.
        ip(&["link", "set", "rltest-gone", "down"]);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!gone_read.is_finished(), "a link that is down is not gone");
        assert!(same(reusable(Some(&cached), cached.0)));
        ip(&["link", "set", "rltest-gone", "up"]);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!gone_read.is_finished());

        ip(&["link", "del", "rltest-gone"]);
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), gone_read)
            .await
            .expect("the interface is deleted and the read waits on")
            .expect("the reader");
        eprintln!("{NAME}: the read ended with: {end}");
        assert!(
            reusable(Some(&cached), cached.0).is_none(),
            "the deleted device would be used again"
        );

        // The next runtime's device takes the name, though the old one is
        // still held.
        let next = up("rltest-gone", gone_ip).expect("the name is free again");
        let cached = ((gone_ip, mask, 1280), next.clone());
        assert!(reusable(Some(&cached), cached.0).is_some());
        assert!(
            reusable(Some(&cached), (kept_ip, mask, 1280)).is_none(),
            "another address needs another device"
        );

        assert!(!kept_read.is_finished(), "the other org's read goes on");
        assert!(kept.is_alive());
        kept_read.abort();
    }
}

// ───────────────────────────────────────────────────────────────────────────
// FR-47 — the last join the server refused
// ───────────────────────────────────────────────────────────────────────────

/// The most recent [`ServerMsg::OverlayJoinRefused`], for `roomler status`.
///
/// A process-global rather than runtime state, and deliberately so: a refusal
/// means the overlay runtime never came up, so there is no runtime to hold it.
/// Same shape as the netcheck and netstate slots the status assembly already
/// reads for HOST-level facts.
static LAST_JOIN_REFUSAL: std::sync::Mutex<Option<localapi::JoinRefusalStatus>> =
    std::sync::Mutex::new(None);

/// Record a refusal. Last-writer-wins: the newest reason is the actionable one.
pub fn record_join_refusal(reason: signaling::OverlayJoinRefusal, detail: &str) {
    let status = localapi::JoinRefusalStatus {
        reason: serde_json::to_value(reason)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            // A tag that will not serialise is not worth losing the whole
            // report over — the detail string still carries the specifics.
            .unwrap_or_else(|| "unknown".to_string()),
        detail: detail.to_string(),
        at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        retryable: reason.is_retryable(),
    };
    if let Ok(mut slot) = LAST_JOIN_REFUSAL.lock() {
        *slot = Some(status);
    }
}

/// The last refusal, if this daemon has seen one.
pub fn last_join_refusal() -> Option<localapi::JoinRefusalStatus> {
    LAST_JOIN_REFUSAL.lock().ok().and_then(|s| s.clone())
}

#[cfg(test)]
mod runtime_alive_tests {
    use super::*;

    /// #4367 — the probe the LocalAPI's `peers` answer asks before it lists
    /// what an org's mesh holds while that org's control socket is down: no
    /// slot is no runtime (the overlay is off or never started), and a slot
    /// whose runtime ended (its receiver dropped) is no runtime either, though
    /// the runtime's view keeps its last list.
    #[test]
    fn a_runtime_is_alive_only_while_its_slot_holds_an_open_channel() {
        // A tenant no other test uses: the slots are process-global.
        let tenant = "t-4367-runtime-alive";
        assert!(!runtime_alive(tenant), "no slot: the overlay never started");

        let (evt_tx, evt_rx) = mpsc::channel::<OverlayEvent>(1);
        RUNTIME_SLOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                tenant.to_string(),
                RuntimeSlot {
                    fingerprint: RuntimeFingerprint {
                        wg_public_key: "pk".into(),
                        netstack_port: None,
                        advertised_routes: Vec::new(),
                        exit_node: None,
                        tenant_id: tenant.into(),
                        server_url: "https://example.invalid".into(),
                    },
                    lan_look: None,
                    evt_tx,
                    run: None,
                },
            );
        assert!(runtime_alive(tenant), "the runtime runs");
        assert!(!runtime_alive("t-4367-another-tenant"), "per tenant");

        // The runtime ends: its loop returns and drops the receiver.
        drop(evt_rx);
        assert!(!runtime_alive(tenant), "the runtime ended");

        RUNTIME_SLOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tenant);
        assert!(!runtime_alive(tenant), "the overlay was turned off");
    }

    /// #5343 — what follows an org's loop begins on a network that is free: the
    /// runtime is told by the end of its channel, and waited for.
    #[tokio::test]
    async fn the_end_of_an_org_waits_for_its_runtime() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tenant = "t-5343-end-org";
        end_org(tenant).await; // an org that holds nothing
        let (evt_tx, mut evt_rx) = mpsc::channel::<OverlayEvent>(1);
        let reverted = Arc::new(AtomicBool::new(false));
        let reverts = reverted.clone();
        let run = tokio::spawn(async move {
            while evt_rx.recv().await.is_some() {}
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            reverts.store(true, Ordering::SeqCst);
        });
        let slot = RuntimeSlot {
            fingerprint: RuntimeFingerprint {
                wg_public_key: "pk".into(),
                netstack_port: None,
                advertised_routes: Vec::new(),
                exit_node: None,
                tenant_id: tenant.into(),
                server_url: "https://example.invalid".into(),
            },
            lan_look: None,
            evt_tx,
            run: Some(run),
        };
        RUNTIME_SLOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tenant.to_string(), slot);
        assert!(runtime_alive(tenant));
        end_org(tenant).await;
        assert!(reverted.load(Ordering::SeqCst), "it ended first");
        assert!(!runtime_alive(tenant));
    }
}

/// #3471 — the look at the LAN addresses on a connect.
#[cfg(test)]
mod lan_look_tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    pub(super) fn services(dir: &std::path::Path) -> crate::ssh::SessionServices {
        crate::ssh::SessionServices {
            power_activity: None,
            asker: crate::ssh::Asker::Here {
                broker: crate::consent::ConsentBroker::new(
                    crate::consent::Mode::AutoGrant,
                    dir.join("consent"),
                )
                .expect("a consent folder"),
                indicator: crate::indicator::ViewerIndicator::disabled(),
                companion: crate::companion::Companion::Fixed(false),
            },
            activity: None,
        }
    }

    /// A device whose running overlay is a channel the cell reads.
    struct Node {
        cfg: AgentConfig,
        dir: tempfile::TempDir,
        events: mpsc::Receiver<OverlayEvent>,
    }

    impl Node {
        /// The slots are process-global: each cell has a `tenant` of its own.
        fn new(tenant: &str) -> Self {
            Self::with_room(tenant, 8)
        }

        fn with_room(tenant: &str, room: usize) -> Self {
            let mut cfg = crate::config::test_fixture();
            let keypair = WgKeypair::generate();
            cfg.tenant_id = tenant.into();
            cfg.overlay_enabled = true;
            cfg.overlay_wg_secret_key = Some(keypair.secret_base64());
            let (evt_tx, events) = mpsc::channel(room);
            let slot = RuntimeSlot {
                fingerprint: fingerprint_of(&cfg, &keypair),
                lan_look: None,
                evt_tx,
                run: None,
            };
            RUNTIME_SLOTS.lock().unwrap().insert(tenant.into(), slot);
            let dir = tempfile::tempdir().unwrap();
            Self { cfg, dir, events }
        }

        /// The overlay's part of a connect. `false`: the overlay is off.
        async fn connects(&self, lan: &'static Look<Arc<Adapters>>) -> bool {
            let (outbound, _) = mpsc::channel(1);
            maybe_start(
                &self.cfg,
                lan,
                crate::token_slot::TokenSlot::new("token"),
                outbound,
                watch::channel(OverlayView::default()).0,
                Default::default(),
                services(self.dir.path()),
            )
            .await
            .is_some()
        }

        /// What the runtime is told next.
        async fn told(&mut self) -> String {
            self.told_within(Duration::from_secs(10)).await
        }

        /// What it is told beyond that: longer than any look of a cell.
        async fn told_more(&mut self) -> String {
            self.told_within(Duration::from_millis(700)).await
        }

        async fn told_within(&mut self, wait: Duration) -> String {
            match tokio::time::timeout(wait, self.events.recv()).await {
                Ok(Some(OverlayEvent::Reattach { .. })) => "re-attach".into(),
                Ok(Some(OverlayEvent::LanFound { lan_ips })) => format!("on {lan_ips:?}"),
                Ok(Some(_)) => "something else".into(),
                Ok(None) => "no sender is left".into(),
                Err(_) => "nothing".into(),
            }
        }
    }

    /// What a look finds on a computer with this one LAN address.
    fn one(ip: Ipv4Addr) -> Arc<Adapters> {
        Arc::new(Adapters {
            lan: vec![(ip, None)],
            ..Default::default()
        })
    }

    /// A look that never returns holds no connect. Five of them leave one
    /// thread and one task behind, and the runtime is told nothing. It does
    /// not keep the overlay of an organisation that is switched off: with no
    /// sender left, its runtime ends.
    #[tokio::test]
    async fn a_lan_look_that_never_returns_holds_no_connect() {
        static ASKED: AtomicU32 = AtomicU32::new(0);
        static NEVER: Look<Arc<Adapters>> = Look::new("the LAN addresses", || {
            ASKED.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(30));
            None
        });
        let mut node = Node::new("t-3471-never");
        for _ in 0..5 {
            let began = Instant::now();
            assert!(node.connects(&NEVER).await);
            let took = began.elapsed();
            assert!(took < Duration::from_secs(1), "the connect stood {took:?}");
            assert_eq!(node.told().await, "re-attach");
            assert_eq!(node.told_more().await, "nothing");
        }
        assert_eq!(ASKED.load(Ordering::SeqCst), 1, "looks");
        let tasks = tokio::runtime::Handle::current().metrics();
        assert_eq!(tasks.num_alive_tasks(), 1, "tasks that wait for it");
        node.cfg.overlay_enabled = false;
        assert!(!node.connects(&NEVER).await);
        assert_eq!(node.told().await, "no sender is left");
    }

    /// A look that hangs is one line in the log, however many connects find it.
    #[test]
    fn a_hung_look_at_the_lan_is_one_line() {
        static NEVER: Look<Arc<Adapters>> = Look::new("the LAN addresses", || {
            std::thread::sleep(Duration::from_secs(30));
            None
        });
        let connects = async {
            let node = Node::new("t-3471-line");
            for _ in 0..3 {
                assert!(node.connects(&NEVER).await);
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            RUNTIME_SLOTS.lock().unwrap().remove("t-3471-line");
        };
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone()).finish();
        // Tokio's time is paused, so the minutes take none.
        let mut paused = tokio::runtime::Builder::new_current_thread();
        let paused = paused.enable_all().start_paused(true).build().unwrap();
        roomler_log_capture::with_default(subscriber, || paused.block_on(connects));
        let text = log.saw("a look at this computer has not answered");
        let lines = text.lines().filter(|l| l.contains("has not answered"));
        assert_eq!(lines.count(), 1, "{text}");
    }

    /// The runtime's channel is full as the look answers, so the task waits in
    /// its send, with a sender of the runtime in hand. The runtime ends all the
    /// same when its organisation is switched off, and when a new one takes its
    /// place, which is not told by the old one's look.
    #[tokio::test]
    async fn a_task_that_waits_for_room_keeps_no_runtime() {
        static LAN: Look<Arc<Adapters>> = Look::new("the LAN addresses", || {
            Some(one(Ipv4Addr::new(198, 51, 100, 7)))
        });
        for replaced in [false, true] {
            let mut node = Node::with_room("t-3471-room", 1);
            assert!(node.connects(&LAN).await);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut new = replaced.then(|| Node::new("t-3471-room"));
            if !replaced {
                node.cfg.overlay_enabled = false;
                assert!(!node.connects(&LAN).await);
            }
            assert_eq!(node.told().await, "re-attach");
            assert_eq!(node.told().await, "no sender is left", "{replaced}");
            if let Some(new) = &mut new {
                assert_eq!(new.told_more().await, "nothing");
            }
        }
        RUNTIME_SLOTS.lock().unwrap().remove("t-3471-room");
    }

    /// A connect that finds a look running does not take its answer, which may
    /// be from before the change: it looks once more.
    #[tokio::test]
    async fn a_connect_does_not_take_an_answer_from_before_it() {
        static SAYS: Mutex<Ipv4Addr> = Mutex::new(Ipv4Addr::new(192, 0, 2, 5));
        static LAN: Look<Arc<Adapters>> = Look::new("the LAN addresses", || {
            let read = *SAYS.lock().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            Some(one(read))
        });
        let mut node = Node::new("t-3471-joined");
        assert!(node.connects(&LAN).await);
        assert_eq!(node.told().await, "re-attach");
        tokio::time::sleep(Duration::from_millis(50)).await;
        *SAYS.lock().unwrap() = Ipv4Addr::new(198, 51, 100, 7);
        assert!(node.connects(&LAN).await);
        assert_eq!(node.told().await, "re-attach");
        assert_eq!(node.told().await, "on [198.51.100.7]");
        assert_eq!(node.told_more().await, "nothing");
        RUNTIME_SLOTS.lock().unwrap().remove("t-3471-joined");
    }

    /// Each connect tells the runtime what its look found, once, behind the
    /// re-attach, late or not. The same set too: the runtime knows what its
    /// sockets are bound to, the last connect does not. A look that failed is
    /// not known, which is neither "no addresses" nor the last answer.
    #[tokio::test]
    async fn each_connect_tells_the_runtime_what_its_look_found() {
        static SAYS: Mutex<Option<Ipv4Addr>> = Mutex::new(None);
        static LAN: Look<Arc<Adapters>> = Look::new("the LAN addresses", || {
            std::thread::sleep(Duration::from_millis(100));
            SAYS.lock().unwrap().map(one)
        });
        let home = Some(Ipv4Addr::new(192, 0, 2, 5));
        let away = Some(Ipv4Addr::new(198, 51, 100, 7));
        let mut node = Node::new("t-3471-tells");
        let looks = [None, home, None, home, home, away];
        for (at, says) in looks.into_iter().enumerate() {
            *SAYS.lock().unwrap() = says;
            assert!(node.connects(&LAN).await);
            assert_eq!(node.told().await, "re-attach", "connect {at}");
            if let Some(ip) = says {
                assert_eq!(node.told().await, format!("on [{ip}]"), "connect {at}");
            }
            assert_eq!(node.told_more().await, "nothing", "connect {at}: {says:?}");
        }
        RUNTIME_SLOTS.lock().unwrap().remove("t-3471-tells");
    }
}

#[cfg(all(test, feature = "overlay-netstack"))]
mod fresh_view_tests {
    use super::*;

    /// #4461 — a fresh runtime starts from an empty view: the org's channel may
    /// hold the last one of a runtime that ended. One that is re-attached
    /// keeps what it published, for it still carries those peers.
    ///
    /// The runtimes this starts never run: a current-thread test polls no
    /// spawned task before it ends, so nothing binds and nothing joins.
    #[tokio::test]
    async fn a_fresh_runtime_clears_the_view_and_a_reattached_one_keeps_it() {
        // A tenant and a port no other test uses: both maps are process-global.
        let tenant = "t-4461-fresh-view";
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = tenant.into();
        cfg.overlay_enabled = true;
        cfg.overlay_wg_secret_key = Some(WgKeypair::generate().secret_base64());
        cfg.netstack_socks_port = Some(41084);
        let services = lan_look_tests::services(dir.path());
        let (view, _) = watch::channel(OverlayView::default());
        let (outbound, _outbound_rx) = mpsc::channel(8);
        let start = || {
            maybe_start(
                &cfg,
                &LAN,
                crate::token_slot::TokenSlot::new("token"),
                outbound.clone(),
                view.clone(),
                Default::default(),
                services.clone(),
            )
        };
        let published = OverlayView {
            self_ip: Some("100.64.0.9".into()),
            ..Default::default()
        };

        view.send_replace(published.clone());
        start().await.expect("a fresh runtime");
        assert_eq!(view.borrow().self_ip, None, "the last runtime's view");

        view.send_replace(published);
        start().await.expect("the same runtime, re-attached");
        assert!(
            view.borrow().self_ip.is_some(),
            "a running mesh keeps its view"
        );

        RUNTIME_SLOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tenant);
        release_org(tenant);
    }
}

/// #5318 — what is left of the overlay's IPv6 after its interface was down, on
/// a real kernel. Root and the opt-in as for `tun_kernel_tests`, whose CI step
/// runs these too, by their names. Each cell works in a network and a mount
/// namespace its own thread makes, so no interface and no setting of the host
/// it runs on is touched.
#[cfg(all(test, target_os = "linux", feature = "overlay-l3"))]
mod down_up_tun_kernel_tests {
    use super::{Arc, per_org_systun_factory, release_org, systun_tun_factory};
    use std::net::Ipv4Addr;
    use tunnel_core::overlay::router::derive_overlay_v6;
    use tunnel_core::overlay::runtime::TunFactory;
    use tunnel_core::overlay::tun::{IF_NAME, TunIo};

    const CONF: &str = "/proc/sys/net/ipv6/conf";
    const MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 252, 0);
    /// What the bring-up says where the address will not outlive a down.
    const NOT_KEPT: &str = "was not told to keep the IPv6 address";
    /// What the route guard says as the address went with IPv6, and as it is back.
    const WENT_OFF: &str = "IPv6 went off on this interface";
    const AGAIN: &str = "its IPv6 address, which went with it, is written again";
    /// And as somebody took it away.
    const TAKEN: &str = "somebody took the IPv6 address";
    /// The target the daemon's log keeps at INFO on every packaged host.
    const KEPT_LOG: &str = " INFO tunnel_core::overlay::route_guard: ";

    /// Runs `cell` in namespaces of its own, or says by name that it did not.
    fn alone(name: &str, cell: impl AsyncFnOnce() + Send + 'static) {
        if std::env::var("ROOMLER_TUN_KERNEL_TEST").as_deref() != Ok("1") {
            eprintln!(
                "SKIPPED down_up_tun_kernel_tests::{name}: set ROOMLER_TUN_KERNEL_TEST=1 and run as root"
            );
            return;
        }
        let ran = std::thread::spawn(move || {
            // SAFETY: two flags and no memory. Only the calling thread moves,
            // with whatever it starts.
            let left = unsafe { libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWNS) };
            assert_eq!(left, 0, "unshare: {}", std::io::Error::last_os_error());
            // No mount made here may reach the host's own tree.
            sh("mount --make-rprivate /");
            let up = sh("ip -o link show up");
            assert!(up.is_empty(), "not a new namespace: {up}");
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(cell());
        });
        if let Err(panic) = ran.join() {
            std::panic::resume_unwind(panic);
        }
    }

    /// Runs one command, its words split at the spaces, and answers its output.
    fn sh(command: &str) -> String {
        let mut words = command.split_whitespace();
        let out = std::process::Command::new(words.next().unwrap())
            .args(words)
            .output()
            .unwrap_or_else(|e| panic!("{command}: {e}"));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{command}: {said}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `keep_addr_on_down` of one folder below [`CONF`].
    fn keep(of: &str) -> String {
        let path = format!("{CONF}/{of}/keep_addr_on_down");
        let read = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        read.trim().to_string()
    }

    /// The addresses of `dev` beyond the link, IPv4 first.
    fn addresses(dev: &str) -> Vec<String> {
        let listed = sh(&format!("ip -o addr show dev {dev} scope global"));
        let address = |line: &str| line.split_whitespace().nth(3).unwrap().to_string();
        listed.lines().map(address).collect()
    }

    /// The device the kernel sends a packet for `peer`'s IPv6 address to, or
    /// what it says instead.
    fn road(peer: Ipv4Addr) -> String {
        let out = std::process::Command::new("ip")
            .args(["-6", "route", "get", &derive_overlay_v6(peer).to_string()])
            .output()
            .expect("ip runs");
        let said = String::from_utf8_lossy(if out.status.success() {
            &out.stdout
        } else {
            &out.stderr
        })
        .into_owned();
        match said.split_once(" dev ") {
            Some((_, dev)) => dev.split_whitespace().next().unwrap().to_string(),
            None => said,
        }
    }

    fn down_and_up(dev: &str) {
        sh(&format!("ip link set {dev} down"));
        sh(&format!("ip link set {dev} up"));
    }

    /// An organisation's device, brought up as its runtime brings one up.
    fn bring_up(factory: &TunFactory, ip: Ipv4Addr) -> Arc<dyn TunIo> {
        factory(ip, MASK, 1280).expect("the bring-up")
    }

    fn org(key: &str, primary: bool) -> TunFactory {
        per_org_systun_factory(key.into(), primary).unwrap()
    }

    /// What an organisation's device brought up for `ip` holds.
    fn both(ip: Ipv4Addr) -> [String; 2] {
        [format!("{ip}/22"), format!("{}/118", derive_overlay_v6(ip))]
    }

    /// What the route guard's waves do with the device, over and over.
    async fn waves(tun: &Arc<dyn TunIo>, own: Ipv4Addr, peer: Ipv4Addr) {
        for _ in 0..3 {
            tun.add_peer_route(peer).await.ok();
            tun.defend_self_route(own).await;
            tun.defend_block_floor().await;
            tun.verify_peer_path_ownership(&[peer]).await;
        }
    }

    /// `disable_ipv6` of one folder below [`CONF`]. The kernel stamps in hundredths
    /// of a second, so two of these in the same one would read as one.
    fn ipv6(of: &str, on: bool) {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let path = format!("{CONF}/{of}/disable_ipv6");
        std::fs::write(&path, if on { "0" } else { "1" }).unwrap_or_else(|e| panic!("{path}: {e}"));
    }

    /// Writes a neighbour timer of the link again as it is. The kernel stamps the link's
    /// IPv6 anew at that, and takes no address.
    fn stamp_moves(dev: &str) {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let path = format!("/proc/sys/net/ipv6/neigh/{dev}/base_reachable_time_ms");
        let now = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        std::fs::write(&path, now.trim()).unwrap_or_else(|e| panic!("{path}: {e}"));
    }

    fn mtu(dev: &str, mtu: u32) {
        std::thread::sleep(std::time::Duration::from_millis(30));
        sh(&format!("ip link set {dev} mtu {mtu}"));
    }

    /// The kernel gives this thread, and each that it starts from here on, no netlink
    /// socket: nobody answers what they ask about a link.
    fn no_answers_here() {
        // `struct seccomp_data`: the number of the call, and its first argument behind
        // the architecture and the instruction's address.
        const CALL: u32 = 0;
        const FIRST: u32 = 16;
        let code = |code: u32| u16::try_from(code).unwrap();
        let load = code(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS);
        let is = code(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K);
        let answer = code(libc::BPF_RET | libc::BPF_K);
        let step = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
        let refused = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
        let mut steps = [
            step(load, CALL, 0, 0),
            step(is, libc::SYS_socket as u32, 0, 3),
            step(load, FIRST, 0, 0),
            step(is, libc::AF_NETLINK as u32, 0, 1),
            step(answer, refused, 0, 0),
            step(answer, libc::SECCOMP_RET_ALLOW, 0, 0),
        ];
        let filter = libc::sock_fprog {
            len: steps.len() as u16,
            filter: steps.as_mut_ptr(),
        };
        // SAFETY: the kernel copies the steps, which outlive the call, for this thread.
        let set = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const filter,
            )
        };
        assert_eq!(set, 0, "the filter: {}", std::io::Error::last_os_error());
    }

    /// What this thread says until the scope drops.
    fn listen() -> (roomler_log_capture::Captured, roomler_log_capture::Scope) {
        let said = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(said.clone())
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        (said, roomler_log_capture::set_default(subscriber))
    }

    /// The lines at INFO or above about the overlay's IPv6 address, but the one
    /// that says it is there. A namespace has no default route, which a line of
    /// its own says.
    fn about_ipv6(said: &str) -> Vec<&str> {
        said.lines()
            .filter(|l| l.contains("IPv6") && !l.contains("DEBUG"))
            .filter(|l| !l.contains("derived IPv6 assigned") && !l.contains("default route"))
            .collect()
    }

    /// The issue's own case, for the devices of two organisations: down and up,
    /// and twice in a row faster than anything of ours could look.
    #[test]
    fn a_link_that_was_down_has_its_ipv6_address_and_road_again() {
        alone(
            "a_link_that_was_down_has_its_ipv6_address_and_road_again",
            async || {
                let orgs = [
                    ("t5318a00", true, [100, 64, 0, 9], [100, 64, 0, 77]),
                    ("t5318b11", false, [100, 80, 0, 9], [100, 80, 0, 77]),
                ]
                .map(|(key, primary, own, peer)| {
                    let own = Ipv4Addr::from(own);
                    let tun = bring_up(&org(key, primary), own);
                    let dev = tun.os_name().unwrap();
                    (key, dev, own, Ipv4Addr::from(peer), tun)
                });
                let there = |when: &str| {
                    for (_, dev, own, peer, _) in &orgs {
                        assert_eq!(addresses(dev), both(*own), "{dev}, {when}");
                        assert_eq!(road(*peer), *dev, "{dev}, {when}");
                    }
                };
                assert_ne!(orgs[0].1, orgs[1].1);
                there("after the bring-up");
                for (_, dev, ..) in &orgs {
                    sh(&format!("ip link set {dev} down"));
                }
                for (_, dev, _, peer, _) in &orgs {
                    let road = road(*peer);
                    assert!(road.contains("unreachable"), "{dev} is down: {road}");
                }
                for (_, dev, ..) in &orgs {
                    sh(&format!("ip link set {dev} up"));
                }
                there("after a down and up");
                for (_, dev, ..) in &orgs {
                    down_and_up(dev);
                    down_and_up(dev);
                }
                there("after two at once");
                for (key, ..) in &orgs {
                    release_org(key);
                }
            },
        );
    }

    /// The value is written for our own interface alone: another program's TUN,
    /// a link that is no TUN, `all` and `default` read as before, and the
    /// others lose their address on a down as they always did. With our device
    /// goes what we wrote.
    #[test]
    fn nothing_that_is_not_ours_is_written() {
        alone("nothing_that_is_not_ours_is_written", async || {
            sh("ip tuntap add dev tun9 mode tun");
            sh("ip link add nic9 type dummy");
            for (dev, own) in [("tun9", "fd00:9::1/64"), ("nic9", "fd00:a::1/64")] {
                sh(&format!("ip link set {dev} up"));
                sh(&format!("ip addr add {own} dev {dev} nodad"));
            }
            let names = || {
                let mut names: Vec<String> = std::fs::read_dir(CONF)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            };
            let others = names();
            let theirs = || others.iter().map(|o| keep(o)).collect::<Vec<_>>();
            assert!(others.contains(&"all".into()) && others.contains(&"tun9".into()));
            let links = || sh("ip -o addr show dev tun9") + &sh("ip -o addr show dev nic9");
            let before = links();

            let own = Ipv4Addr::new(100, 64, 4, 9);
            let tun = bring_up(&org("t5318c22", true), own);
            waves(&tun, own, Ipv4Addr::new(100, 64, 4, 77)).await;
            assert_eq!(keep(IF_NAME), "1");
            assert_eq!(theirs(), vec!["0"; others.len()], "{others:?}");
            assert_eq!(links(), before);
            for dev in ["tun9", "nic9"] {
                assert_eq!(addresses(dev).len(), 1, "{dev}");
                down_and_up(dev);
                assert!(addresses(dev).is_empty(), "{dev} is not ours to keep");
            }
            assert_eq!(addresses(IF_NAME), both(own));

            // #5371: IPv6 off and on for all of them. Ours alone is written again.
            for (dev, theirs) in [("tun9", "fd00:9::1/64"), ("nic9", "fd00:a::1/64")] {
                sh(&format!("ip addr add {theirs} dev {dev} nodad"));
            }
            ipv6("all", false);
            waves(&tun, own, Ipv4Addr::new(100, 64, 4, 77)).await;
            ipv6("all", true);
            waves(&tun, own, Ipv4Addr::new(100, 64, 4, 77)).await;
            assert_eq!(addresses(IF_NAME), both(own));
            for dev in ["tun9", "nic9"] {
                assert!(addresses(dev).is_empty(), "{dev} is not ours to write");
            }
            assert_eq!(theirs(), vec!["0"; others.len()], "{others:?}");

            drop(tun);
            release_org("t5318c22");
            assert_eq!(names(), others, "ours goes with its device");
            assert_eq!(theirs(), vec!["0"; others.len()], "{others:?}");
        });
    }

    /// #5371: what takes every IPv6 address off a link by itself, slowly, with looks
    /// while it is away, and faster than anything of ours could look. The address
    /// and its road are back, a down and up keeps them again, and the link of
    /// another organisation is written to only where it lost its own.
    fn went_with_ipv6(name: &'static str, cause: &'static str) {
        alone(name, async move || {
            let keys = ["t5371a00", "t5371b11"];
            let own = [[100, 64, 32, 9], [100, 80, 32, 9]].map(Ipv4Addr::from);
            let peer = [[100, 64, 32, 77], [100, 80, 32, 77]].map(Ipv4Addr::from);
            let tuns = [0, 1].map(|n| bring_up(&org(keys[n], n == 0), own[n]));
            let devs = [0, 1].map(|n| tuns[n].os_name().unwrap());
            let lost = if cause == "all" { 2 } else { 1 };
            let switch = |on: bool| match cause {
                "all" => ipv6("all", on),
                "link" => ipv6(&devs[0], on),
                _ => mtu(&devs[0], if on { 1280 } else { 1000 }),
            };
            let look = async || {
                for n in 0..2 {
                    waves(&tuns[n], own[n], peer[n]).await;
                }
            };
            for case in ["slowly", "at once"] {
                let (said, _scope) = listen();
                switch(false);
                for n in 0..lost {
                    assert_eq!(addresses(&devs[n]), [format!("{}/22", own[n])], "{case}");
                }
                if case == "slowly" {
                    look().await;
                }
                switch(true);
                look().await;
                for n in 0..2 {
                    assert_eq!(addresses(&devs[n]), both(own[n]), "{case}");
                    assert_eq!(road(peer[n]), devs[n], "{case}");
                    assert_eq!(keep(&devs[n]), "1", "{case}");
                }
                let text = said.text();
                let lines = about_ipv6(&text);
                let of = |words: &str| lines.iter().filter(|l| l.contains(words)).count();
                let went_off = if case == "slowly" { lost } else { 0 };
                assert_eq!(
                    (of(WENT_OFF), of(AGAIN)),
                    (went_off, lost),
                    "{case}: {text}"
                );
                assert_eq!(lines.len(), went_off + lost, "{case}: {text}");
                assert!(lines.iter().all(|l| l.contains(KEPT_LOG)), "{case}: {text}");
                for n in 0..2 {
                    down_and_up(&devs[n]);
                    assert_eq!(addresses(&devs[n]), both(own[n]), "{case}, down and up");
                }
                look().await;
            }
            drop(tuns);
            for key in keys {
                release_org(key);
            }
        });
    }

    #[test]
    fn an_address_is_back_after_ipv6_was_off_on_the_host() {
        went_with_ipv6("an_address_is_back_after_ipv6_was_off_on_the_host", "all");
    }

    #[test]
    fn an_address_is_back_after_ipv6_was_off_on_the_link() {
        went_with_ipv6("an_address_is_back_after_ipv6_was_off_on_the_link", "link");
    }

    #[test]
    fn an_address_is_back_after_the_mtu_was_below_1280() {
        went_with_ipv6("an_address_is_back_after_the_mtu_was_below_1280", "mtu");
    }

    /// #5371: for as long as IPv6 is off, one line, and no try to write.
    #[test]
    fn while_ipv6_is_off_nothing_is_written() {
        alone("while_ipv6_is_off_nothing_is_written", async || {
            let own = Ipv4Addr::new(100, 64, 36, 9);
            let tun = bring_up(&org("t5371c22", true), own);
            for cause in ["IPv6", "the MTU"] {
                let (said, _scope) = listen();
                match cause {
                    "IPv6" => ipv6("all", false),
                    _ => mtu(IF_NAME, 1000),
                }
                for _ in 0..40 {
                    tun.defend_self_route(own).await;
                }
                let text = said.text();
                let all = text.lines().filter(|l| l.contains("IPv6")).count();
                assert_eq!(all, 1, "DEBUG lines too, {cause}: {text}");
                assert!(text.contains(WENT_OFF), "{cause}: {text}");
                match cause {
                    "IPv6" => ipv6("all", true),
                    _ => mtu(IF_NAME, 1280),
                }
                tun.defend_self_route(own).await;
                assert_eq!(addresses(IF_NAME), both(own), "{cause}");
            }
            drop(tun);
            release_org("t5371c22");
        });
    }

    /// An administrator who takes the address away while the link is up is
    /// obeyed: no wave writes it again, and no down and up brings it back, nor does
    /// IPv6 off and on (#5371). One line says so. Once somebody writes it, it is
    /// looked after again.
    #[test]
    fn an_address_taken_away_by_hand_stays_away() {
        alone("an_address_taken_away_by_hand_stays_away", async || {
            let own = Ipv4Addr::new(100, 64, 8, 9);
            let peer = Ipv4Addr::new(100, 64, 8, 77);
            let tun = bring_up(&org("t5318d33", true), own);
            assert_eq!(addresses(IF_NAME), both(own));
            let v6 = format!("{}/118", derive_overlay_v6(own));
            let (said, _scope) = listen();
            waves(&tun, own, peer).await;
            sh(&format!("ip -6 addr del {v6} dev {IF_NAME}"));
            waves(&tun, own, peer).await;
            assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
            down_and_up(IF_NAME);
            waves(&tun, own, peer).await;
            assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
            ipv6("all", false);
            waves(&tun, own, peer).await;
            ipv6("all", true);
            waves(&tun, own, peer).await;
            ipv6(IF_NAME, false);
            waves(&tun, own, peer).await;
            ipv6(IF_NAME, true);
            waves(&tun, own, peer).await;
            mtu(IF_NAME, 1000);
            mtu(IF_NAME, 1280);
            waves(&tun, own, peer).await;
            assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
            let text = said.text();
            let lines = about_ipv6(&text);
            assert_eq!(lines.len(), 1, "{text}");
            assert!(lines[0].contains(TAKEN), "{text}");
            assert!(lines[0].contains(KEPT_LOG), "{text}");

            sh(&format!("ip -6 addr add {v6} dev {IF_NAME}"));
            waves(&tun, own, peer).await;
            ipv6("all", false);
            ipv6("all", true);
            waves(&tun, own, peer).await;
            assert_eq!(addresses(IF_NAME), both(own));
            drop(tun);
            release_org("t5318d33");
        });
    }

    /// #5371: the kernel's stamp of the link's IPv6 moves, and IPv6 stays on. An
    /// address that somebody took away before that, with no look in between, stays
    /// away each time, also where every address went with it. And IPv6 off and on
    /// behind such a stamp is still seen.
    #[test]
    fn a_stamp_that_moves_alone_brings_no_address_back() {
        alone(
            "a_stamp_that_moves_alone_brings_no_address_back",
            async || {
                let own = Ipv4Addr::new(100, 64, 40, 9);
                let tun = bring_up(&org("t5371d44", true), own);
                let v6 = format!("{}/118", derive_overlay_v6(own));
                for round in 0..5 {
                    tun.defend_self_route(own).await;
                    if round % 2 == 1 {
                        stamp_moves(IF_NAME);
                        tun.defend_self_route(own).await;
                        sh(&format!("ip -6 addr flush dev {IF_NAME}"));
                    } else {
                        sh(&format!("ip -6 addr del {v6} dev {IF_NAME}"));
                        stamp_moves(IF_NAME);
                    }
                    tun.defend_self_route(own).await;
                    stamp_moves(IF_NAME);
                    tun.defend_self_route(own).await;
                    assert_eq!(addresses(IF_NAME), [format!("{own}/22")], "round {round}");
                    // The flush took the link's own address too, which an off and on makes.
                    ipv6(IF_NAME, false);
                    ipv6(IF_NAME, true);
                    sh(&format!("ip -6 addr add {v6} dev {IF_NAME}"));
                }
                tun.defend_self_route(own).await;
                stamp_moves(IF_NAME);
                tun.defend_self_route(own).await;
                ipv6(IF_NAME, false);
                ipv6(IF_NAME, true);
                stamp_moves(IF_NAME);
                tun.defend_self_route(own).await;
                assert_eq!(addresses(IF_NAME), both(own));
                drop(tun);
                release_org("t5371d44");
            },
        );
    }

    /// #5371: what takes no IPv6 away brings no address back. Somebody takes ours away, one
    /// of these follows before anything looks, and the address stays away, in one line.
    #[test]
    fn what_leaves_ipv6_alone_brings_no_address_back() {
        alone(
            "what_leaves_ipv6_alone_brings_no_address_back",
            async || {
                let own = Ipv4Addr::new(100, 64, 52, 9);
                let v6 = format!("{}/118", derive_overlay_v6(own));
                for what in [
                    "ip link set roomler0 mtu 1400",
                    "sysctl -qw net.ipv6.conf.all.forwarding=1",
                    "sysctl -qw net.ipv6.conf.roomler0.disable_ipv6=0",
                    "ip link set roomler0 carrier off",
                    "ip link set roomler0 carrier on",
                    "ip addr add fd00:b::1/64 dev roomler0 nodad",
                    "ip link set roomler0 txqueuelen 700",
                    "ip link set roomler0 up",
                ] {
                    let tun = bring_up(&org("t5371a77", true), own);
                    assert_eq!(addresses(IF_NAME), both(own), "{what}");
                    let (said, _scope) = listen();
                    sh(&format!("ip -6 addr del {v6} dev {IF_NAME}"));
                    // A stamp that moved in the hundredth of the last one would not be seen.
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    sh(what);
                    waves(&tun, own, Ipv4Addr::new(100, 64, 52, 77)).await;
                    assert!(!addresses(IF_NAME).contains(&v6), "{what}");
                    let text = said.text();
                    let lines = about_ipv6(&text);
                    assert_eq!(lines.len(), 1, "{what}: {text}");
                    assert!(lines[0].contains(TAKEN), "{what}: {text}");
                    drop(tun);
                    release_org("t5371a77");
                }
            },
        );
    }

    /// #5371: a look whose questions the kernel does not answer writes nothing and says
    /// nothing, with IPv6 off and with it on again. The next one that is answered writes
    /// the address.
    #[test]
    fn a_look_without_an_answer_writes_and_says_nothing() {
        alone(
            "a_look_without_an_answer_writes_and_says_nothing",
            async || {
                let own = Ipv4Addr::new(100, 64, 60, 9);
                let tun = bring_up(&org("t5371c99", true), own);
                for on in [false, true] {
                    ipv6(IF_NAME, on);
                    let unanswered = tun.clone();
                    let text = std::thread::spawn(move || {
                        no_answers_here();
                        let asks = std::process::Command::new("ip").arg("link").output();
                        assert!(!asks.unwrap().status.success(), "the kernel answers here");
                        let (said, _scope) = listen();
                        let one = tokio::runtime::Builder::new_current_thread().build();
                        one.unwrap().block_on(async {
                            for _ in 0..5 {
                                unanswered.defend_self_route(own).await;
                            }
                        });
                        tracing::info!("the looks are over");
                        said.saw("the looks are over")
                    });
                    let text = text.join().expect("the looks without an answer");
                    assert!(!text.contains("IPv6"), "DEBUG lines too, on: {on}: {text}");
                    assert_eq!(addresses(IF_NAME), [format!("{own}/22")], "on: {on}");
                }
                let (said, _scope) = listen();
                tun.defend_self_route(own).await;
                assert_eq!(addresses(IF_NAME), both(own));
                let text = said.text();
                assert_eq!(about_ipv6(&text).len(), 1, "{text}");
                assert!(about_ipv6(&text)[0].contains(AGAIN), "{text}");
                drop(tun);
                release_org("t5371c99");
            },
        );
    }

    /// #3471: in a pass of the route guard whose overlay has ended nothing of #5371 is
    /// written, neither the address nor what the MTU's fall took along, and no line says
    /// that it was. The next overlay's first look writes both.
    #[test]
    fn a_pass_whose_overlay_has_ended_writes_no_address() {
        alone(
            "a_pass_whose_overlay_has_ended_writes_no_address",
            async || {
                let own = Ipv4Addr::new(100, 64, 68, 9);
                let tun = bring_up(&org("t5371e11", true), own);
                mtu(IF_NAME, 1000);
                mtu(IF_NAME, 1280);
                let (said, _scope) = listen();
                for _ in 0..3 {
                    tunnel_core::overlay::in_an_ended_pass(tun.defend_self_route(own)).await;
                }
                assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
                assert_eq!(keep(IF_NAME), "0");
                tracing::info!("the looks are over");
                let text = said.saw("the looks are over");
                assert!(!text.contains("IPv6"), "DEBUG lines too: {text}");

                tun.defend_self_route(own).await;
                assert_eq!(addresses(IF_NAME), both(own));
                assert_eq!(keep(IF_NAME), "1");
                let text = said.text();
                assert_eq!(about_ipv6(&text).len(), 1, "{text}");
                assert!(about_ipv6(&text)[0].contains(AGAIN), "{text}");
                drop(tun);
                release_org("t5371e11");
            },
        );
    }

    /// #5371: a write that is refused is tried three times and said once, however often
    /// the stamp moves. IPv6 off and on starts anew.
    #[test]
    fn a_write_that_is_refused_ends() {
        alone("a_write_that_is_refused_ends", async || {
            let own = Ipv4Addr::new(100, 64, 44, 9);
            let tun = bring_up(&org("t5371e55", true), own);
            let program = sh("which ip");
            let program = std::fs::canonicalize(program.trim()).unwrap();
            let refuses = std::fs::canonicalize("/bin/false").unwrap();
            let (program, refuses) = (program.display(), refuses.display());
            ipv6(IF_NAME, false);
            ipv6(IF_NAME, true);
            let (said, _scope) = listen();
            sh(&format!("mount --bind {refuses} {program}"));
            for _ in 0..10 {
                tun.defend_self_route(own).await;
                stamp_moves(IF_NAME);
            }
            sh(&format!("umount {program}"));
            let text = said.text();
            let of = |words: &str| text.lines().filter(|l| l.contains(words)).count();
            assert_eq!(of("could not be written again"), 1, "{text}");
            assert_eq!(of("the IPv6 address is refused again"), 2, "{text}");
            assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
            ipv6(IF_NAME, false);
            ipv6(IF_NAME, true);
            tun.defend_self_route(own).await;
            assert_eq!(addresses(IF_NAME), both(own));
            drop(tun);
            release_org("t5371e55");
        });
    }

    /// #5371: our link has another name now, and another link has ours. The address is
    /// written to the link that is ours.
    #[test]
    fn a_link_that_took_our_name_gets_no_address() {
        alone("a_link_that_took_our_name_gets_no_address", async || {
            let own = Ipv4Addr::new(100, 64, 48, 9);
            let tun = bring_up(&org("t5371f66", true), own);
            sh(&format!("ip link set {IF_NAME} down"));
            sh(&format!("ip link set {IF_NAME} name moved9"));
            sh("ip link set moved9 up");
            sh(&format!("ip link add {IF_NAME} type dummy"));
            sh(&format!("ip link set {IF_NAME} up"));
            tun.defend_self_route(own).await;
            ipv6("all", false);
            ipv6("all", true);
            tun.defend_self_route(own).await;
            assert_eq!(addresses("moved9"), both(own));
            assert!(addresses(IF_NAME).is_empty(), "{:?}", addresses(IF_NAME));
            drop(tun);
            release_org("t5371f66");
        });
    }

    /// #5371: our link is deleted, and somebody makes one with its name. That one has no
    /// address of ours to miss: nothing is written to it, and nothing is said.
    #[test]
    fn a_link_in_place_of_our_deleted_one_gets_no_address() {
        alone(
            "a_link_in_place_of_our_deleted_one_gets_no_address",
            async || {
                let own = Ipv4Addr::new(100, 64, 64, 9);
                let tun = bring_up(&org("t5371d00", true), own);
                sh(&format!("ip link del {IF_NAME}"));
                sh(&format!("ip link add {IF_NAME} type dummy"));
                sh(&format!("ip link set {IF_NAME} up"));
                let (said, _scope) = listen();
                tun.defend_self_route(own).await;
                ipv6("all", false);
                tun.defend_self_route(own).await;
                ipv6("all", true);
                tun.defend_self_route(own).await;
                assert!(addresses(IF_NAME).is_empty(), "{:?}", addresses(IF_NAME));
                tracing::info!("the looks are over");
                let text = said.saw("the looks are over");
                assert!(!text.contains("IPv6"), "{text}");
                drop(tun);
                release_org("t5371d00");
            },
        );
    }

    /// The device's address changes while its link is down (a new lease, a new
    /// enrolment): the kept one does not outlive it. And an organisation that
    /// leaves takes its own away.
    #[test]
    fn an_address_that_changed_while_the_link_was_down_is_gone() {
        alone(
            "an_address_that_changed_while_the_link_was_down_is_gone",
            async || {
                let key = "t5318e44";
                let [old, new] = [9, 10].map(|last| Ipv4Addr::new(100, 64, 12, last));
                // The one device of a daemon with one organisation has the whole /96.
                for (shape, factory, plen) in [
                    ("an organisation's own", org(key, true), 118),
                    ("the one device", systun_tun_factory().unwrap(), 96),
                ] {
                    let both = |ip| {
                        [
                            format!("{ip}/22"),
                            format!("{}/{plen}", derive_overlay_v6(ip)),
                        ]
                    };
                    let tun = bring_up(&factory, old);
                    sh(&format!("ip link set {IF_NAME} down"));
                    assert_eq!(addresses(IF_NAME), both(old), "{shape}: kept over the down");
                    // The runtime ends on the other address, and the next one
                    // brings its device up.
                    drop(tun);
                    let tun = bring_up(&factory, new);
                    assert_eq!(addresses(IF_NAME), both(new), "{shape}");
                    sh(&format!("ip link set {IF_NAME} up"));
                    down_and_up(IF_NAME);
                    assert_eq!(addresses(IF_NAME), both(new), "{shape}, down and up");

                    drop(tun);
                    release_org(key);
                    let left = std::path::Path::new(CONF).join(IF_NAME).exists();
                    assert_eq!(left, shape == "the one device", "{shape}");
                }
            },
        );
    }

    /// IPv6 is switched off on the host: the bring-up goes on with IPv4 and says
    /// so in one line, and nothing after it says or tries anything until IPv6 is on.
    /// Then the address is written (#5371).
    #[test]
    fn with_ipv6_off_one_line_says_so() {
        alone("with_ipv6_off_one_line_says_so", async || {
            std::fs::write(format!("{CONF}/default/disable_ipv6"), "1").unwrap();
            let own = Ipv4Addr::new(100, 64, 16, 9);
            let (said, _scope) = listen();
            let tun = bring_up(&org("t5318f55", true), own);
            waves(&tun, own, Ipv4Addr::new(100, 64, 16, 77)).await;
            down_and_up(IF_NAME);
            waves(&tun, own, Ipv4Addr::new(100, 64, 16, 77)).await;
            assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
            let text = said.text();
            let lines = about_ipv6(&text);
            assert_eq!(lines.len(), 1, "{text}");
            assert!(lines[0].contains("derived-IPv6 assign failed"), "{text}");
            ipv6(IF_NAME, true);
            waves(&tun, own, Ipv4Addr::new(100, 64, 16, 77)).await;
            assert_eq!(addresses(IF_NAME), both(own));
            let text = said.saw(AGAIN);
            assert_eq!(about_ipv6(&text).len(), 2, "{text}");
            drop(tun);
            release_org("t5318f55");
        });
    }

    /// Where the kernel cannot be told, the bring-up goes on, the address is
    /// there, and one line at INFO says what a down will do: the kernel takes the
    /// address, and the next wave writes it again (#5371). A container has
    /// `/proc/sys` read-only; a kernel before 4.6 does not have the file.
    #[test]
    fn a_kernel_that_cannot_be_told_is_one_quiet_line() {
        for (case, own) in [("read-only", 9u8), ("no file", 10), ("no IPv6 folder", 11)] {
            alone(
                "a_kernel_that_cannot_be_told_is_one_quiet_line",
                async move || {
                    match case {
                        "read-only" => {
                            sh("mount --bind /proc/sys /proc/sys");
                            sh("mount -o remount,bind,ro /proc/sys");
                        }
                        _ => {
                            sh(&format!("mount -t tmpfs none {CONF}"));
                            if case == "no file" {
                                std::fs::create_dir(format!("{CONF}/{IF_NAME}")).unwrap();
                            }
                        }
                    }
                    let own = Ipv4Addr::new(100, 64, 20, own);
                    let (said, _scope) = listen();
                    let tun = bring_up(&org("t5318a66", true), own);
                    assert_eq!(addresses(IF_NAME), both(own), "{case}");
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    down_and_up(IF_NAME);
                    assert_eq!(addresses(IF_NAME), [format!("{own}/22")], "{case}");
                    waves(&tun, own, Ipv4Addr::new(100, 64, 20, 77)).await;
                    assert_eq!(addresses(IF_NAME), both(own), "{case}");
                    let text = said.saw("derived IPv6 assigned");
                    let mut lines = about_ipv6(&text);
                    let said_again = lines.iter().filter(|l| l.contains(AGAIN)).count();
                    assert_eq!(said_again, 1, "{case}: {text}");
                    lines.retain(|l| !l.contains(AGAIN));
                    // With no IPv6 at all the address's own line is the one.
                    let due = usize::from(case != "no IPv6 folder");
                    assert_eq!(lines.len(), due, "{case}: {text}");
                    for line in lines {
                        assert!(line.contains(NOT_KEPT), "{case}: {text}");
                        assert!(line.contains(KEPT_LOG), "{case}: {text}");
                    }
                    let made = std::path::Path::new(CONF).join(IF_NAME);
                    let made = made.join("keep_addr_on_down").exists();
                    assert_eq!(made, case == "read-only", "{case}: a file was made");
                    drop(tun);
                    release_org("t5318a66");
                },
            );
        }
    }

    /// A TUN somebody made for us beforehand outlives the daemon, and so would
    /// the value and a kept address: it is left as it is.
    #[test]
    fn a_device_that_outlives_the_daemon_is_not_told() {
        alone(
            "a_device_that_outlives_the_daemon_is_not_told",
            async || {
                sh(&format!("ip tuntap add dev {IF_NAME} mode tun"));
                let own = Ipv4Addr::new(100, 64, 24, 9);
                let (said, _scope) = listen();
                let tun = bring_up(&org("t5318b77", true), own);
                assert_eq!(addresses(IF_NAME), both(own));
                assert_eq!(keep(IF_NAME), "0");
                let text = said.text();
                assert_eq!(about_ipv6(&text).len(), 1, "{text}");
                assert!(about_ipv6(&text)[0].contains(NOT_KEPT), "{text}");
                assert!(about_ipv6(&text)[0].contains(KEPT_LOG), "{text}");
                drop(tun);
                release_org("t5318b77");
                // It is still there, and a down cleans it as it always did.
                sh(&format!("ip link set {IF_NAME} down"));
                assert_eq!(addresses(IF_NAME), [format!("{own}/22")]);
            },
        );
    }

    /// An administrator's own word for every new interface stands.
    #[test]
    fn an_administrators_word_stands() {
        alone("an_administrators_word_stands", async || {
            std::fs::write(format!("{CONF}/default/keep_addr_on_down"), "-1").unwrap();
            let own = Ipv4Addr::new(100, 64, 28, 9);
            let (said, _scope) = listen();
            let tun = bring_up(&org("t5318c88", true), own);
            assert_eq!(addresses(IF_NAME), both(own));
            assert_eq!(keep(IF_NAME), "-1");
            let text = said.saw("derived IPv6 assigned");
            assert!(about_ipv6(&text).is_empty(), "{text}");
            drop(tun);
            release_org("t5318c88");
        });
    }
}

/// #5369 — a running node for `cfg`'s org that takes nothing: its queue is
/// full, so a re-attach waits for room. The node lives as long as the queue's
/// end that this returns.
#[cfg(test)]
pub(crate) fn a_node_that_takes_nothing(cfg: &mut AgentConfig) -> mpsc::Receiver<OverlayEvent> {
    let keypair = WgKeypair::generate();
    cfg.overlay_enabled = true;
    cfg.overlay_wg_secret_key = Some(keypair.secret_base64());
    let (evt_tx, events) = mpsc::channel(1);
    let filler = OverlayEvent::LanFound {
        lan_ips: Vec::new(),
    };
    assert!(evt_tx.try_send(filler).is_ok(), "room for one");
    let slot = RuntimeSlot {
        fingerprint: fingerprint_of(cfg, &keypair),
        lan_look: None,
        evt_tx,
        run: None,
    };
    RUNTIME_SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cfg.tenant_id.clone(), slot);
    events
}
