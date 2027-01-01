// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Phase 1 subnet-router forwarding + NAT.
//!
//! When a node advertises subnet routes, it must **forward** overlay→LAN traffic
//! and **masquerade** it so LAN hosts reply to the router itself (zero LAN-side
//! config — Tailscale's default). This module enables IP forwarding + NAT scoped
//! to the overlay CIDR at startup and reverts it on `Drop` (mirroring the WFP
//! guard's cleanup pattern).
//!
//! Best-effort: every command failure is logged, never fatal to the daemon. The
//! agent runs as a privileged service, so it has the rights. #3562 — but a
//! failure that leaves the exit's IPv4 dead withdraws the node's route offer
//! (with the failing step's own words as the reason) and is retried with a
//! backoff ([`OfferTracker`]); one that leaves IPv4 working keeps the offer.
//! The exit also states whether it serves IPv6, from its own IPv6 NAT outcome.
//!
//! - **Linux:** `sysctl net.ipv4.ip_forward=1` + `iptables -t nat -A POSTROUTING
//!   -s <overlay-cidr> -j MASQUERADE`, plus `filter`/`FORWARD` ACCEPT rules for
//!   the overlay interface — container hosts (Docker/containerd, the k8s fleet)
//!   default the `FORWARD` chain policy to DROP, which silently swallows
//!   forwarded packets despite `ip_forward=1` (P5/A4).
//! - **Windows:** `Set-NetIPInterface -Forwarding Enabled` on the overlay NIC +
//!   **WinNAT** `New-NetNat -InternalIPInterfaceAddressPrefix <overlay-cidr>` —
//!   the modern, scriptable, no-reboot NAT engine (Win10 1607+/Server 2016+),
//!   the same one Docker/WSL2 use. Skipped when an overlapping `Get-NetNat`
//!   already exists (WinNAT rejects overlapping internal prefixes).
//! - **macOS (FR-97 P1b):** pf, in our own anchor under the stock
//!   `com.apple/*` wildcard, enabled with a `pfctl -E` reference token, and
//!   `net.inet.ip.forwarding` put back as found: see [`super::pf`].
//! - Other platforms: no-op.
//!
//! Only the *advertising* node needs this; clients of a subnet route need just
//! the route + router-table entry (no NAT).

#[allow(unused_imports)]
use tracing::{info, warn};

/// #5050 — the stop's own revert of what a Windows router turned on.
#[cfg(any(target_os = "windows", test))]
mod stop;
/// #5310 — a PowerShell that undoes something of a Windows router, and who waits for it.
#[cfg(any(target_os = "windows", test))]
mod undo;

/// WinNAT instance name (Windows only).
#[cfg(target_os = "windows")]
const NAT_NAME: &str = "roomler-overlay";

/// RAII guard for the OS forwarding/NAT state. `Drop` reverts whatever `enable`
/// installed. A guard with `active == false` (nothing advertised, or setup
/// failed) is an inert no-op.
pub struct SubnetRouterGuard {
    /// Multi-org v2 — the overlay adapter these rules were scoped to (the
    /// `Drop` revert must name the SAME device the setup did).
    if_name: String,
    /// FR-47 P5e — EVERY block of the org's address space, not just the one
    /// this node is addressed in.
    ///
    /// A subnet router masquerades traffic *sourced from the overlay* out its
    /// uplink. Under multi-block a peer in block 1 reaching a LAN behind a
    /// router in block 0 is still overlay-sourced, and NATing only block 0
    /// would let its packets out un-masqueraded — the far side would reply to
    /// an address it cannot route to, and the flow would black-hole one way.
    ///
    /// One entry for every network that has not grown, which issues exactly
    /// the commands the single-CIDR version did.
    overlay_cidrs: Vec<String>,
    active: bool,
    /// FR-97 P0b-2b — the interfaces whose IPv4 forwarding this router relies
    /// on, as `setup` found them; `Drop` releases each, and the last holder of
    /// an interface we turned on switches it back off.
    #[cfg(target_os = "windows")]
    forwarding: Vec<super::host_ledger::FwdTarget>,
    /// The WinNAT instances this router relies on, in [`HELD_NAT`]: made by its
    /// setup, or found.
    #[cfg(target_os = "windows")]
    nat: Vec<String>,
    /// FR-97 P1b — the pf serve `Drop` stops: our anchor, our pf references,
    /// and forwarding as found.
    #[cfg(target_os = "macos")]
    pf: Option<super::pf::Serve>,
}

/// FR-97 P0b-2b — this process's forwarding holds, shared by every router
/// guard (one per org): see [`super::host_ledger::ForwardingHolds`].
#[cfg(target_os = "windows")]
static FORWARDING: std::sync::Mutex<super::host_ledger::ForwardingHolds> =
    std::sync::Mutex::new(super::host_ledger::ForwardingHolds::new());

/// #5050 — every step a router takes on the host, setup and revert, enters
/// here, and the daemon's stop closes it ([`note_stopping`]).
#[cfg(target_os = "windows")]
static STOP: stop::StopGate = stop::StopGate::new();

/// #5310 — whether a router may be set up beside what is still to be undone.
#[cfg(target_os = "windows")]
static WAY: undo::Way = undo::Way::new();

/// The WinNAT instances of ours that are still to be taken out, because the program
/// that does it was not started. In the ledger too. [`undo_what_is_owed`] takes them
/// out, unless a setup has the name again.
#[cfg(target_os = "windows")]
static OWED_NAT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Those of which it is said that they are still to be taken out: once, until they
/// are, or until a router has them.
#[cfg(target_os = "windows")]
static SAID_NAT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The WinNAT instances that this process's routers rely on, a name once for each of
/// them. The names are the same for every org and runtime, so a router's end leaves
/// alone what another has.
#[cfg(target_os = "windows")]
static HELD_NAT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Read by a setup for as long as it runs, and written by [`undo_what_is_owed`]:
/// that never undoes under a router that is being set up.
#[cfg(target_os = "windows")]
static SETUPS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Enable forwarding + NAT for `overlay_cidr` when `advertised_routes` is
/// non-empty. Returns a guard that reverts on `Drop`. A no-op (inert guard) when
/// nothing is advertised or the platform is unsupported.
///
/// Multi-org v2 — `if_name` is the overlay adapter to scope the rules to
/// (formerly a module-level constant): per-org adapters must NAT/forward
/// THEIR device, not the historical singleton. Legacy callers pass the
/// device's own OS name, falling back to
/// [`tun::IF_NAME`](crate::overlay::tun::IF_NAME).
///
/// #3562 — it also says what the setup did ([`SetupOutcome`]): whether the
/// exit's IPv4 forwarding and NAT came up, and whether it serves IPv6. It
/// REPORTS and never reverts on its own: the runtime decides, through
/// [`OfferTracker`], whether the offer stays, and drops a guard it withdraws
/// (a forced offer keeps a partial guard exactly as before).
pub async fn enable(
    if_name: &str,
    overlay_cidrs: &[String],
    advertised_routes: &[String],
) -> (SubnetRouterGuard, SetupOutcome) {
    if advertised_routes.is_empty() {
        return (
            SubnetRouterGuard::inert(if_name, overlay_cidrs),
            SetupOutcome {
                v4: Ok(()),
                v6: false,
            },
        );
    }
    #[cfg(target_os = "windows")]
    let (outcome, forwarding, nat) = setup(if_name, overlay_cidrs, advertised_routes).await;
    #[cfg(target_os = "macos")]
    let (outcome, pf) = super::pf::serve(if_name, overlay_cidrs).await;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let outcome = setup(if_name, overlay_cidrs, advertised_routes).await;
    // Arm the guard on any platform where `setup` installs rules, so `Drop`
    // reverts even a PARTIALLY-applied ruleset (each `-D` / `Remove-NetNat` is
    // idempotent — reverting an absent rule is a harmless no-op). The outcome
    // only drives the log level here. Previously `active = setup()`, which
    // leaked the rules that DID apply whenever one of the (now multiple, P5/A4)
    // commands failed. macOS: armed whenever a serve exists to stop.
    #[cfg(target_os = "macos")]
    let active = pf.is_some();
    // #5310 — a setup that did not begin has nothing to revert: the instances are the
    // undo's that it gave way to.
    #[cfg(not(target_os = "macos"))]
    let active = cfg!(any(target_os = "linux", target_os = "windows"))
        && outcome.failed_step() != Some(SetupStep::EarlierRouter);
    match &outcome.v4 {
        Ok(()) if active => {
            info!(%if_name, cidrs = ?overlay_cidrs, routes = ?advertised_routes, v6 = outcome.v6,
                "overlay: subnet-router forwarding + NAT enabled");
        }
        Err(f) if active => {
            warn!(%if_name, cidrs = ?overlay_cidrs, reason = %f.reason(),
                "overlay: subnet-router forwarding/NAT not fully enabled (see prior errors)");
        }
        _ => {}
    }
    (
        SubnetRouterGuard {
            if_name: if_name.to_string(),
            overlay_cidrs: overlay_cidrs.to_vec(),
            active,
            #[cfg(target_os = "windows")]
            forwarding,
            #[cfg(target_os = "windows")]
            nat,
            #[cfg(target_os = "macos")]
            pf,
        },
        outcome,
    )
}

impl SubnetRouterGuard {
    /// A guard that reverts nothing: nothing was set up, or what was set up
    /// has been handed to a revert of its own (#3562).
    pub(crate) fn inert(if_name: &str, overlay_cidrs: &[String]) -> Self {
        SubnetRouterGuard {
            if_name: if_name.to_string(),
            overlay_cidrs: overlay_cidrs.to_vec(),
            active: false,
            #[cfg(target_os = "windows")]
            forwarding: Vec::new(),
            #[cfg(target_os = "windows")]
            nat: Vec::new(),
            #[cfg(target_os = "macos")]
            pf: None,
        }
    }
}

/// FR-97 P0b — what a node offers its peers: every route it was configured
/// to advertise, or none, with the reason it cannot serve them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteOffer {
    pub routes: Vec<String>,
    pub withheld: Option<String>,
    /// The routes it was configured to advertise, where the host could not be asked yet
    /// whether it can serve them. None of them is offered: the runtime asks again
    /// ([`OfferTracker`]).
    pub unasked: Vec<String>,
    /// #5310 — it is not asked before what an earlier router left on it is undone
    /// ([`way_is_clear`]).
    pub(crate) behind_an_undo: bool,
}

impl RouteOffer {
    /// None of `advertised` yet: the host is asked again.
    fn not_yet(advertised: Vec<String>, why: &Unproven) -> Self {
        RouteOffer {
            routes: Vec::new(),
            withheld: Some(why.text()),
            unasked: advertised,
            behind_an_undo: *why == Unproven::EarlierRouter,
        }
    }
}

/// Why this host is not known to forward and NAT for the overlay ([`probe`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unproven {
    /// It said that it cannot, and why.
    CannotServe(String),
    /// It was not asked: another program has the file open that asks it. That says
    /// nothing about the host, so it is asked again.
    #[cfg_attr(not(windows), allow(dead_code))]
    NotAsked,
    /// #5310 — it was not asked: what an earlier router left on it is not undone yet. A
    /// setup beside that could lose its own WinNAT instance to it.
    #[cfg_attr(not(windows), allow(dead_code))]
    EarlierRouter,
}

impl Unproven {
    /// What the node says while it has not been asked.
    const NOT_ASKED: &str = "another program has Windows' PowerShell in use, so this device \
        could not check yet whether it can forward and NAT for its peers; it checks again";

    /// What it says while an earlier router is still to be undone.
    const EARLIER_ROUTER: &str = "Windows has not removed yet what an earlier router on this \
        device left (its WinNAT instance, its forwarding); no route is offered until it has, \
        and this device keeps trying";

    fn text(&self) -> String {
        match self {
            Self::CannotServe(why) => why.clone(),
            Self::NotAsked => Self::NOT_ASKED.into(),
            Self::EarlierRouter => Self::EARLIER_ROUTER.into(),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn explained(self, why: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::CannotServe(e) => Self::CannotServe(why(e)),
            not_asked => not_asked,
        }
    }
}

/// FR-97 P0b — offer `/0` and subnet routes only where this host can forward
/// and NAT for the overlay.
///
/// [`enable`] runs after the join, because it needs the netmap's address
/// space, so a node used to offer whatever it was configured to and find out
/// afterwards whether it could serve it. Where it could not, an admin could
/// approve the offer and every client that took it black-holed: a Mac, which
/// has no NAT arm at all, and a Windows Home PC, which ships the `winnat`
/// service without its management class (#2077). This asks first, so such a
/// node advertises nothing and says why: in `roomler status`, and in its join.
///
/// `ROOMLERD_ROUTE_OFFER_UNPROBED=1` skips the probe and offers as before.
///
/// FR-97 P0c-3 — `netstack`: this node's device is the userspace netstack,
/// which offers nothing whatever the host's NAT could do ([`netstack_offer`]).
pub async fn gate_offer(advertised: Vec<String>, netstack: bool) -> RouteOffer {
    if let Some(offer) = netstack_offer(&advertised, netstack) {
        return offer;
    }
    // #5310 — before the first join nothing waits for a program that may never end.
    if !advertised.is_empty() && an_earlier_router_is_there() {
        return RouteOffer::not_yet(advertised, &Unproven::EarlierRouter);
    }
    gate_offer_with(advertised, unprobed(), probe()).await
}

/// Through the node env chain like every other knob, so the config-backed
/// fallback and the older prefix are honoured too.
fn unprobed() -> bool {
    crate::env::flag("ROUTE_OFFER_UNPROBED", false)
}

/// FR-97 P0c-3 — why a netstack node offers no route.
pub const NETSTACK_FORWARDS_NOTHING: &str =
    "this node runs the userspace netstack, which forwards nothing for its peers";

/// FR-97 P0c-3 — a netstack node terminates every packet addressed to it in
/// its own userspace stack and forwards none, so a `/0` or a subnet it
/// advertised would black-hole every peer that took it, however well the
/// host's own NAT works. A certainty rather than a probe, so
/// `ROUTE_OFFER_UNPROBED` does not lift it. `None` = not netstack, or nothing
/// to offer: the probe decides. Pure.
fn netstack_offer(advertised: &[String], netstack: bool) -> Option<RouteOffer> {
    (netstack && !advertised.is_empty()).then(|| RouteOffer {
        withheld: Some(NETSTACK_FORWARDS_NOTHING.to_string()),
        ..Default::default()
    })
}

async fn gate_offer_with(
    advertised: Vec<String>,
    unprobed: bool,
    probe: impl std::future::Future<Output = Result<(), Unproven>>,
) -> RouteOffer {
    let serves = advertised.is_empty() || unprobed;
    match if serves { Ok(()) } else { probe.await } {
        Ok(()) => RouteOffer {
            routes: advertised,
            ..Default::default()
        },
        Err(Unproven::CannotServe(why)) => RouteOffer {
            withheld: Some(why),
            ..Default::default()
        },
        Err(not_asked) => RouteOffer::not_yet(advertised, &not_asked),
    }
}

/// What a retry of a node's offer came to ([`try_again`]).
#[derive(Debug)]
pub(crate) enum Retried {
    /// The host was asked again, and did not say that it can.
    Unproven(Unproven),
    /// The setup ran, for routes that the host can serve.
    SetUp(SetupOutcome),
}

/// One retry for [`OfferTracker`]: the setup of `routes`, behind the probe where the
/// host was not `asked` yet, as at a start.
pub(crate) async fn try_again(
    if_name: &str,
    overlay_cidrs: &[String],
    routes: &[String],
    asked: bool,
) -> (SubnetRouterGuard, Retried) {
    let not_yet = if asked {
        Ok(())
    } else if way_is_blocked() {
        see_that_it_is_undone();
        Err(Unproven::EarlierRouter)
    } else if unprobed() {
        Ok(())
    } else {
        probe().await
    };
    if let Err(e) = not_yet {
        let nothing = SubnetRouterGuard::inert(if_name, overlay_cidrs);
        return (nothing, Retried::Unproven(e));
    }
    let (guard, outcome) = enable(if_name, overlay_cidrs, routes).await;
    (guard, Retried::SetUp(outcome))
}

// ---- #3562: the offer follows what setup did, and the exit states IPv6 ----

/// #3562 — the setup step whose failure leaves the exit's IPv4 dead, so the
/// offer is withdrawn. A re-offer compares the step, never the error's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    /// IPv4 forwarding: `net.ipv4.ip_forward` reads 0 (Linux), the
    /// forwarding script left a needed adapter off (Windows),
    /// `net.inet.ip.forwarding` (macOS).
    Forwarding,
    /// The translation: MASQUERADE (Linux), `New-NetNat` with no other
    /// WinNAT covering the block (Windows), the pf anchor (macOS).
    Nat,
    /// Linux: a FORWARD rule that did not append, on a chain whose policy
    /// drops.
    ForwardChain,
    /// macOS: `pfctl -E` gave no reference token.
    PfEnable,
    /// #5310 — Windows: what an earlier router left is not undone yet, so this setup
    /// has not begun.
    EarlierRouter,
    /// The setup task itself did not finish.
    Task,
}

impl SetupStep {
    fn what(self) -> &'static str {
        match self {
            SetupStep::Forwarding => "IPv4 forwarding could not be enabled",
            SetupStep::Nat => "NAT could not be set up",
            SetupStep::ForwardChain => "the FORWARD chain drops the overlay's traffic",
            SetupStep::PfEnable => "pf could not be enabled",
            SetupStep::EarlierRouter => Unproven::EARLIER_ROUTER,
            SetupStep::Task => "exit setup did not finish",
        }
    }
}

/// How long a reason may be on the device, as a probe's is ([`probe_cmd`]).
/// The server bounds what it stores again.
const REASON_MAX: usize = 200;

/// #3562 — a setup step that failed, with the failing command's own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFailure {
    pub step: SetupStep,
    pub detail: String,
}

impl SetupFailure {
    /// The withdrawal's reason, for `roomler status`, the join and the admin
    /// row. Bounded.
    pub fn reason(&self) -> String {
        let detail = self.detail.trim();
        let text = if detail.is_empty() {
            self.step.what().to_string()
        } else {
            format!("{}: {detail}", self.step.what())
        };
        text.chars().take(REASON_MAX).collect()
    }
}

/// #3562 — what [`enable`] did: whether the exit's IPv4 forwarding and NAT
/// came up (`v4`), and whether it serves IPv6 (`v6`, from its own IPv6 NAT
/// outcome: never on Windows, whose WinNAT is IPv4-only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupOutcome {
    pub v4: Result<(), SetupFailure>,
    pub v6: bool,
}

impl SetupOutcome {
    fn failed_step(&self) -> Option<SetupStep> {
        self.v4.as_ref().err().map(|f| f.step)
    }
}

/// Does the offer make this node an exit (a default route, by the clients'
/// own rule, `route_guard::peer_is_approved_exit`)? Only an exit states
/// whether it serves IPv6.
fn offers_exit(routes: &[String]) -> bool {
    routes
        .iter()
        .filter_map(|r| super::router::Cidr::parse(r))
        .any(|c| c.is_default_route())
}

/// #3562 — the offer after a setup, and what the exit states about IPv6.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetupOffer {
    pub offer: RouteOffer,
    pub exit_serves_v6: Option<bool>,
    pub failed_step: Option<SetupStep>,
}

/// #3562 — the offer that follows a setup of `serve_routes` (what the probe
/// passed). `None` when there is nothing to serve: the probe's decision
/// stands. A failed IPv4 setup withdraws every route, all or nothing as the
/// probe does, and states nothing; otherwise the exit states its IPv6 outcome
/// when `state_v6` (`ROOMLERD_EXIT_V6_STATEMENT`, on by default). Pure.
pub(crate) fn offer_after_setup(
    serve_routes: &[String],
    outcome: &SetupOutcome,
    state_v6: bool,
) -> Option<SetupOffer> {
    if serve_routes.is_empty() {
        return None;
    }
    Some(match &outcome.v4 {
        Err(f) => SetupOffer {
            offer: RouteOffer {
                withheld: Some(f.reason()),
                ..Default::default()
            },
            exit_serves_v6: None,
            failed_step: Some(f.step),
        },
        Ok(()) => SetupOffer {
            offer: RouteOffer {
                routes: serve_routes.to_vec(),
                ..Default::default()
            },
            exit_serves_v6: (state_v6 && offers_exit(serve_routes)).then_some(outcome.v6),
            failed_step: None,
        },
    })
}

/// #3562 — the first retry of a failed setup comes this long after it, then
/// twice as long each time, up to [`NAT_RETRY_CAP`].
pub(crate) const NAT_RETRY_BASE: std::time::Duration = std::time::Duration::from_secs(30);
/// #3562 — a structural failure (another WinNAT holding an overlapping
/// prefix) waits for an admin: the host tries twice an hour.
pub(crate) const NAT_RETRY_CAP: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// #3562 — the wait before retry `attempt` (0 = the first):
/// `min(30 s · 2^attempt, 30 min)`, jittered down by at most a fifth so a
/// fleet that failed together does not retry together. `jitter` is clamped to
/// `0..=1`. Never above the cap. Pure.
pub(crate) fn nat_retry_delay(attempt: u32, jitter: f64) -> std::time::Duration {
    let base = NAT_RETRY_BASE
        .saturating_mul(1u32 << attempt.min(6))
        .min(NAT_RETRY_CAP);
    let jitter = if jitter.is_nan() {
        0.0
    } else {
        jitter.clamp(0.0, 1.0)
    };
    let permille = 800 + (200.0 * jitter).round() as u64;
    std::time::Duration::from_millis(base.as_millis() as u64 * permille / 1000)
}

/// #3562 — a node's route offer over its life: the probe's before the first
/// join, then each setup's, and when setup runs again. The runtime feeds it
/// the outcomes and the clock; it says when the server's copy went stale.
/// Pure.
///
/// A host that could not be asked at the start ([`Unproven::NotAsked`]) offers nothing
/// and is asked again, by the schedule of every step that was not started. The setup and
/// the offer follow its yes, as at a start. Its no is what the probe's always was. One
/// that an earlier router is still to be undone on is asked as soon as that is
/// ([`way_is_clear`]).
#[derive(Debug, Clone)]
pub(crate) struct OfferTracker {
    serve_routes: Vec<String>,
    offer: RouteOffer,
    asks: crate::start::Again,
    exit_serves_v6: Option<bool>,
    failed_step: Option<SetupStep>,
    attempt: u32,
    retry_at: Option<std::time::Instant>,
    state_v6: bool,
    force: bool,
}

impl OfferTracker {
    /// From the probe's offer, before the first join. An exit that offers a
    /// default route states that it does not serve IPv6 until its own setup
    /// says otherwise: absent is reserved for an exit from before #3562.
    /// `force` = `ROOMLERD_ROUTE_OFFER_UNPROBED=1`: offer as before, whatever
    /// setup did.
    pub(crate) fn new(probed: RouteOffer, state_v6: bool, force: bool) -> Self {
        let exit_serves_v6 = (state_v6 && offers_exit(&probed.routes)).then_some(false);
        OfferTracker {
            serve_routes: probed.routes.clone(),
            offer: probed,
            asks: Default::default(),
            exit_serves_v6,
            failed_step: None,
            attempt: 0,
            retry_at: None,
            state_v6,
            force,
        }
    }

    /// What the node offers now (into the join, the view and its own NAT
    /// scope).
    pub(crate) fn offer(&self) -> &RouteOffer {
        &self.offer
    }

    /// What the node states about IPv6 now.
    pub(crate) fn exit_serves_v6(&self) -> Option<bool> {
        self.exit_serves_v6
    }

    /// The routes a setup serves: the probe's, whatever the offer is now.
    pub(crate) fn serve_routes(&self) -> &[String] {
        &self.serve_routes
    }

    /// Withdrawn because a setup failed (not because the probe withheld).
    pub(crate) fn withdrawn(&self) -> bool {
        self.failed_step.is_some()
    }

    /// Has the host said whether it can serve?
    fn asked(&self) -> bool {
        self.offer.unasked.is_empty()
    }

    /// #5310 — does that retry wait for what an earlier router left to be undone
    /// ([`way_is_clear`])?
    pub(crate) fn is_behind_an_undo(&self) -> bool {
        self.offer.behind_an_undo
    }

    /// #5310 — it is: the retry is due at `now`.
    pub(crate) fn way_cleared(&mut self, now: std::time::Instant) {
        self.offer.behind_an_undo = false;
        self.asks = Default::default();
        if self.withdrawn() {
            self.retry_at = Some(now);
        }
    }

    /// Does the offer wait for a retry, of the probe or of the setup?
    pub(crate) fn tries_again(&self) -> bool {
        self.withdrawn() || !self.asked()
    }

    /// Is that retry due?
    pub(crate) fn retry_due(&self, now: std::time::Instant) -> bool {
        if self.asked() {
            self.retry_at.is_some_and(|t| now >= t)
        } else {
            self.asks.due(now)
        }
    }

    /// What [`try_again`] is given: the routes, and whether the host was asked.
    pub(crate) fn to_try(&self) -> (Vec<String>, bool) {
        let asked = self.asked();
        let routes = if asked {
            &self.serve_routes
        } else {
            &self.offer.unasked
        };
        (routes.clone(), asked)
    }

    /// What a retry that did not finish came to: no setup ran for a host that may not
    /// have been asked.
    pub(crate) fn unfinished(&self, detail: String) -> Retried {
        if !self.asked() {
            return Retried::Unproven(Unproven::NotAsked);
        }
        let step = SetupStep::Task;
        Retried::SetUp(SetupOutcome {
            v4: Err(SetupFailure { step, detail }),
            v6: false,
        })
    }

    /// A retry ran. `true` = the offer the server holds is stale: re-join.
    pub(crate) fn on_retry(
        &mut self,
        retried: Retried,
        now: std::time::Instant,
        jitter: f64,
    ) -> bool {
        match retried {
            // Why it was not asked can have changed. That alone is no re-join.
            Retried::Unproven(why @ (Unproven::NotAsked | Unproven::EarlierRouter)) => {
                self.asks.not_started(now, crate::start::Again::MOST);
                let unasked = std::mem::take(&mut self.offer.unasked);
                self.offer = RouteOffer::not_yet(unasked, &why);
                false
            }
            Retried::Unproven(Unproven::CannotServe(why)) => {
                self.offer = RouteOffer {
                    withheld: Some(why),
                    ..Default::default()
                };
                true
            }
            Retried::SetUp(outcome) => {
                let unasked = std::mem::take(&mut self.offer.unasked);
                if !unasked.is_empty() {
                    self.serve_routes = unasked;
                }
                self.on_setup(&outcome, now, jitter)
            }
        }
    }

    /// A setup ran (at start or as a retry). `true` = the offer the server
    /// holds is stale: re-join. A failure (not forced) withdraws and
    /// schedules the next retry; a success restores and stops retrying. The
    /// key is (routes, the failed step, the IPv6 statement): a failure's text
    /// alone never re-joins, so a host where the same step keeps failing
    /// re-joins once, when it withdraws.
    pub(crate) fn on_setup(
        &mut self,
        outcome: &SetupOutcome,
        now: std::time::Instant,
        jitter: f64,
    ) -> bool {
        let forced;
        // #5310 — a setup that did not begin serves nothing, whoever wants the offer.
        let behind_an_undo = outcome.failed_step() == Some(SetupStep::EarlierRouter);
        let outcome = if self.force && !behind_an_undo {
            forced = SetupOutcome {
                v4: Ok(()),
                v6: outcome.v6,
            };
            &forced
        } else {
            outcome
        };
        let Some(next) = offer_after_setup(&self.serve_routes, outcome, self.state_v6) else {
            return false;
        };
        if next.failed_step.is_some() {
            self.retry_at = Some(now + nat_retry_delay(self.attempt, jitter));
            self.attempt = self.attempt.saturating_add(1);
        } else {
            self.retry_at = None;
            self.attempt = 0;
        }
        let changed = (&next.offer.routes, next.failed_step, next.exit_serves_v6)
            != (&self.offer.routes, self.failed_step, self.exit_serves_v6);
        if changed {
            self.offer = next.offer;
            self.failed_step = next.failed_step;
            self.exit_serves_v6 = next.exit_serves_v6;
        }
        self.offer.behind_an_undo = behind_an_undo;
        changed
    }
}

/// WinNAT has no IPv6 API: a Windows exit never serves IPv6 (FR-97 D1).
#[cfg(any(test, target_os = "windows"))]
const WINNAT_SERVES_V6: bool = false;

/// #3562 — a Windows setup's outcome, steps judged in the order they run:
/// forwarding (the script), then the NAT. Pure.
#[cfg(any(test, target_os = "windows"))]
fn windows_outcome(fwd: Result<(), String>, nat: Result<(), String>) -> SetupOutcome {
    let v4 = match (fwd, nat) {
        (Err(detail), _) => Err(SetupFailure {
            step: SetupStep::Forwarding,
            detail,
        }),
        (Ok(()), Err(detail)) => Err(SetupFailure {
            step: SetupStep::Nat,
            detail,
        }),
        (Ok(()), Ok(())) => Ok(()),
    };
    windows_outcome_of(v4)
}

#[cfg(any(test, target_os = "windows"))]
fn windows_outcome_of(v4: Result<(), SetupFailure>) -> SetupOutcome {
    SetupOutcome {
        v4,
        v6: WINNAT_SERVES_V6,
    }
}

/// #3562 — did a forwarding script that exited non-zero leave the exit's
/// IPv4 dead? `Some(why)` when the overlay adapter does not forward, when a
/// default route's egress adapter does not, or when no route's egress does.
/// `None` when only some subnet's egress refused (a VPN miniport that will
/// not forward, say): those routes are degraded as before, and a working
/// exit is never withdrawn for them. Reads the script's `OVERLAY`, `ROUTE`
/// and `AFTER` lines. Pure.
#[cfg(any(test, target_os = "windows"))]
fn windows_forwarding_dead(report: &str, routes: &[String]) -> Option<String> {
    let mut overlay: Option<&str> = None;
    let mut route_if: Vec<(&str, &str)> = Vec::new();
    let mut after: Vec<(&str, &str)> = Vec::new();
    for line in report.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        match f.as_slice() {
            ["OVERLAY", i] => overlay = Some(*i),
            ["ROUTE", c, i] => route_if.push((*c, *i)),
            ["AFTER", i, state] => after.push((*i, *state)),
            _ => {}
        }
    }
    let forwards = |i: &str| after.iter().any(|&(j, s)| j == i && s == "Enabled");
    let Some(overlay) = overlay else {
        return Some("the overlay adapter was not found".into());
    };
    if !forwards(overlay) {
        return Some("forwarding is off on the overlay adapter".into());
    }
    let egress_forwards = |r: &str| {
        route_if
            .iter()
            .find(|&&(c, _)| c == r)
            .is_some_and(|&(_, i)| forwards(i))
    };
    let is_default = |r: &str| super::router::Cidr::parse(r).is_some_and(|c| c.is_default_route());
    if let Some(r) = routes
        .iter()
        .find(|r| is_default(r.as_str()) && !egress_forwards(r.as_str()))
    {
        return Some(format!("forwarding is off on the egress adapter of {r}"));
    }
    if !routes.iter().any(|r| egress_forwards(r.as_str())) {
        return Some("forwarding is off on every advertised route's egress adapter".into());
    }
    None
}

/// #3562 — the first `New-NetNat` failure that leaves a block un-NATed.
/// WinNAT refuses a prefix that overlaps another instance's, and the setup
/// already skips an IDENTICAL one; a block that another ACTIVE instance's
/// prefix CONTAINS is translated by that instance, so its refusal kills
/// nothing. `active_nats` holds `<name> <prefix>` lines. Pure.
#[cfg(any(test, target_os = "windows"))]
fn winnat_uncovered(failures: Vec<(String, String)>, active_nats: &str) -> Result<(), String> {
    let covering: Vec<ipnet::Ipv4Net> = active_nats
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter_map(|p| p.parse().ok())
        .collect();
    for (block, err) in failures {
        let covered = block
            .parse::<ipnet::Ipv4Net>()
            .is_ok_and(|b| covering.iter().any(|c| c.contains(&b)));
        if covered {
            warn!(%block, %err, "overlay: WinNAT refused our instance, but another active WinNAT's prefix contains this block and translates it — the exit keeps its offer");
        } else {
            return Err(err);
        }
    }
    Ok(())
}

/// `/proc/sys` flags: `"1\n"` → on. `None` when it cannot be read. Pure.
#[cfg(any(test, target_os = "linux"))]
fn sysctl_flag(text: &str) -> Option<bool> {
    text.trim().parse::<i64>().ok().map(|v| v != 0)
}

/// The FORWARD chain's policy from `iptables -S FORWARD`: `Some(true)` for
/// ACCEPT, `Some(false)` for DROP, `None` when it cannot be read. Pure.
#[cfg(any(test, target_os = "linux"))]
fn forward_policy_accepts(iptables_s: &str) -> Option<bool> {
    iptables_s
        .lines()
        .find_map(|l| l.trim().strip_prefix("-P FORWARD "))
        .and_then(|p| match p.trim() {
            "ACCEPT" => Some(true),
            "DROP" => Some(false),
            _ => None,
        })
}

/// #3562 — a Linux exit's IPv4 outcome, steps judged in the order setup runs
/// them. `ip_forward` reading 0 is dead, whatever `sysctl -w` returned (and a
/// read-only `/proc/sys` on a host that already forwards is fine). A
/// MASQUERADE that failed is dead. A FORWARD rule that did not append is dead
/// only where the chain's policy drops; with an ACCEPT policy, or one that
/// cannot be read, the exit keeps its offer: never withdraw on a guess. Pure.
#[cfg(any(test, target_os = "linux"))]
fn linux_v4_outcome(
    ip_forward: Option<bool>,
    nat: Result<(), String>,
    fwd_rules: Result<(), String>,
    forward_policy: Option<bool>,
) -> Result<(), SetupFailure> {
    if ip_forward == Some(false) {
        return Err(SetupFailure {
            step: SetupStep::Forwarding,
            detail: "net.ipv4.ip_forward reads 0 after sysctl -w net.ipv4.ip_forward=1".into(),
        });
    }
    nat.map_err(|detail| SetupFailure {
        step: SetupStep::Nat,
        detail,
    })?;
    match fwd_rules {
        Err(detail) if forward_policy == Some(false) => Err(SetupFailure {
            step: SetupStep::ForwardChain,
            detail,
        }),
        _ => Ok(()),
    }
}

/// #3562 — does this host have an IPv6 uplink? A usable `::/0` in
/// `/proc/net/ipv6_route` (up, not a reject route, not on `lo` or the
/// overlay adapter) on a device that holds a global address in
/// `/proc/net/if_inet6` (scope 0, neither tentative nor failed DAD).
/// ip6tables applies its rules on a v4-only host too, so the rules alone
/// would make "this exit serves IPv6" a lie there. Pure.
#[cfg(any(test, target_os = "linux"))]
fn has_v6_uplink(ipv6_route: &str, if_inet6: &str, overlay_if: &str) -> bool {
    const RTF_UP: u32 = 0x0001;
    const RTF_REJECT: u32 = 0x0200;
    const IFA_F_DADFAILED: u32 = 0x08;
    const IFA_F_TENTATIVE: u32 = 0x40;
    let global_on = |dev: &str| {
        if_inet6.lines().any(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            f.len() >= 6
                && f[5] == dev
                && u32::from_str_radix(f[3], 16) == Ok(0)
                && u32::from_str_radix(f[4], 16)
                    .is_ok_and(|fl| fl & (IFA_F_DADFAILED | IFA_F_TENTATIVE) == 0)
        })
    };
    ipv6_route.lines().any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 10 {
            return false;
        }
        let default = f[0].len() == 32 && f[0].bytes().all(|b| b == b'0') && f[1] == "00";
        let usable =
            u32::from_str_radix(f[8], 16).is_ok_and(|fl| fl & RTF_UP != 0 && fl & RTF_REJECT == 0);
        let dev = f[9];
        default && usable && dev != "lo" && dev != overlay_if && global_on(dev)
    })
}

/// #3562 — a Linux exit serves IPv6 only when its ip6tables NAT and FORWARD
/// rules applied, IPv6 forwarding reads on, and it has an IPv6 uplink. Pure.
#[cfg(any(test, target_os = "linux"))]
fn linux_v6_outcome(rules_ok: bool, forwarding: Option<bool>, uplink: bool) -> bool {
    rules_ok && forwarding == Some(true) && uplink
}

/// A `/proc` file's text, empty when it cannot be read.
#[cfg(target_os = "linux")]
fn read_proc(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Can this host forward and NAT for the overlay? `Err` says why not.
#[cfg(target_os = "linux")]
async fn probe() -> Result<(), Unproven> {
    // `setup` writes its MASQUERADE and FORWARD rules with iptables, so a host
    // where iptables cannot use the nat table (no binary, not root, no
    // NET_ADMIN in a container) cannot serve. A per-user daemon is the common
    // case.
    probe_cmd(&["iptables", "-t", "nat", "-S", "POSTROUTING"])
        .await
        .map_err(|no| {
            no.explained(|e| {
                format!(
                    "iptables cannot use the nat table ({e}), so this host cannot forward or NAT \
                     for its peers"
                )
            })
        })
}

/// Can this host forward and NAT for the overlay? `Err` says why not, or that it could
/// not be asked.
#[cfg(target_os = "windows")]
async fn probe() -> Result<(), Unproven> {
    // `setup` creates a WinNAT instance. The class that manages WinNAT comes
    // with the Hyper-V feature, not with the edition: Windows Home cannot
    // install Hyper-V (`Invalid class`), and Pro or Enterprise without it
    // answer `Not found` too. FR-97 field, a Windows 11 Enterprise eval VM:
    // absent with Hyper-V and Containers off, still absent with Containers
    // on, present once Hyper-V was enabled.
    probe_cmd(&[
        "powershell",
        "-NoProfile",
        "-Command",
        "try { Get-CimClass -Namespace root/StandardCimv2 -ClassName MSFT_NetNat \
         -ErrorAction Stop | Out-Null; exit 0 } \
         catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }",
    ])
    .await
    .map_err(|no| {
        no.explained(|e| {
            format!(
                "WinNAT is not available ({e}): Windows provides it with the Hyper-V feature, \
                 which Windows Home cannot install and Pro or Enterprise leave off by default, \
                 so this device cannot be an exit node or a subnet router"
            )
        })
    })
}

/// Can this Mac forward and NAT for the overlay? `Err` says why not: the
/// kill switch, a pf this daemon cannot drive (a per-user daemon), or a main
/// ruleset that does not evaluate `com.apple/*` (FR-97 P1b).
#[cfg(target_os = "macos")]
async fn probe() -> Result<(), Unproven> {
    tokio::task::spawn_blocking(super::pf::probe)
        .await
        .unwrap_or_else(|e| Err(format!("the probe task failed: {e}")))
        .map_err(Unproven::CannotServe)
}

/// Can this host forward and NAT for the overlay? Not on this platform.
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
async fn probe() -> Result<(), Unproven> {
    Err(Unproven::CannotServe(
        "this platform has no NAT for the overlay, so it cannot be an exit node or a \
         subnet router"
            .into(),
    ))
}

/// `args` as a command of the system's, to be started as [`crate::start`] says.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn hidden_command(args: &[String]) -> std::process::Command {
    let mut cmd = crate::start::system_command(&args[0]);
    cmd.args(&args[1..]);
    cmd
}

/// Run a probe off the reactor, hidden on Windows. `Err` carries the first
/// line of its stderr (bounded: it travels into the status and the join). A probe
/// whose program was in use has said nothing.
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn probe_cmd(args: &[&str]) -> Result<(), Unproven> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    crate::start::blocking(move || {
        let why = match crate::start::output_kept(&mut hidden_command(&args)) {
            Ok(o) if o.status.success() => return Ok(()),
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stderr);
                let line = text.lines().map(str::trim).find(|l| !l.is_empty());
                match line {
                    Some(l) => l.chars().take(200).collect(),
                    None => format!("{} exited with {}", args[0], o.status),
                }
            }
            #[cfg(target_os = "windows")]
            Err(e) if roomler_no_wait::is_held(&e) => return Err(Unproven::NotAsked),
            Err(e) => format!("{} could not start: {e}", args[0]),
        };
        Err(Unproven::CannotServe(why))
    })
    .await
    .unwrap_or_else(|e| {
        let why = format!("the probe task failed: {e}");
        Err(Unproven::CannotServe(why))
    })
}

#[cfg(target_os = "linux")]
async fn setup(
    if_name: &str,
    overlay_cidrs: &[String],
    _advertised_routes: &[String],
) -> SetupOutcome {
    // Global forwarding (leave it on at teardown — another service may rely on
    // it; we only remove our own rules).
    let _ = run(vec![
        "sysctl".into(),
        "-w".into(),
        "net.ipv4.ip_forward=1".into(),
    ])
    .await;
    // #3562 — what the kernel says, not what `sysctl` returned: a container
    // with a read-only `/proc/sys` refuses the write on a host that already
    // forwards, and that exit works.
    let ip_forward = sysctl_flag(&read_proc("/proc/sys/net/ipv4/ip_forward"));
    // NAT: masquerade overlay-sourced traffic out the host's uplink so the far
    // side replies to the router itself (zero peer-side config).
    //
    // FR-47 P5e — one rule per BLOCK. A single-block org issues exactly the one
    // command this used to, so the live subnet-router path is unchanged; a
    // grown org gets a rule for each of its ranges, because a peer in block 1
    // is just as overlay-sourced as one in block 0.
    let mut nat: Result<(), String> = Ok(());
    for cidr in overlay_cidrs {
        let r = run_step(vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-A".into(),
            "POSTROUTING".into(),
            "-s".into(),
            cidr.into(),
            "-j".into(),
            "MASQUERADE".into(),
        ])
        .await;
        // Every block's rule still runs; the first failure is the reason.
        if nat.is_ok() {
            nat = r;
        }
    }
    // filter/FORWARD ACCEPT (P5/A4): container hosts (Docker/containerd — the
    // k8s fleet buildhost/fleet-host-1/fleet-host-2) default the FORWARD chain policy to DROP, so
    // `ip_forward=1` + NAT alone silently drop forwarded packets. Explicitly
    // accept overlay→uplink and the established return path. Needed by BOTH
    // subnet-routers and exit nodes; the subnet-router path only ever "worked"
    // on LANs whose upstream router had a permissive FORWARD policy.
    let fwd_out = run_step(vec![
        "iptables".into(),
        "-A".into(),
        "FORWARD".into(),
        "-i".into(),
        if_name.into(),
        "-j".into(),
        "ACCEPT".into(),
    ])
    .await;
    let fwd_ret = run_step(vec![
        "iptables".into(),
        "-A".into(),
        "FORWARD".into(),
        "-o".into(),
        if_name.into(),
        "-m".into(),
        "conntrack".into(),
        "--ctstate".into(),
        "RELATED,ESTABLISHED".into(),
        "-j".into(),
        "ACCEPT".into(),
    ])
    .await;
    let fwd_rules = fwd_out.and(fwd_ret);
    // #3562 — a FORWARD rule that did not append kills the exit only where
    // the chain drops: read its policy (read-only) to tell.
    let forward_policy = if fwd_rules.is_err() {
        let (_, text) = run_capture(vec!["iptables".into(), "-S".into(), "FORWARD".into()]).await;
        forward_policy_accepts(&text)
    } else {
        None
    };
    // P5/S3b — IPv6 exit egress, independent of the v4 result: a v4-only
    // uplink never costs the v4 offer. #3562 — its outcome is what the exit
    // states, so clients turn IPv6 on only through an exit that serves it.
    let v6 = setup_v6(if_name).await;
    let v4 = linux_v4_outcome(ip_forward, nat, fwd_rules.clone(), forward_policy);
    if v4.is_ok() {
        if let Err(e) = &fwd_rules {
            warn!(err = %e, policy_accepts = ?forward_policy,
                "overlay: a FORWARD rule did not append, and the chain's policy does not drop (or could not be read) — the exit keeps its offer");
        }
        if ip_forward.is_none() {
            warn!(
                "overlay: /proc/sys/net/ipv4/ip_forward could not be read after enabling it — the exit keeps its offer"
            );
        }
    }
    SetupOutcome { v4, v6 }
}

/// P5/S3b — enable IPv6 forwarding + MASQUERADE on an exit node (Linux). Best-
/// effort + logged independently of v4: a v4-only uplink (no v6, no `ip6tables`)
/// simply leaves v6 egress unavailable. #3562 — `true` only when this exit
/// serves IPv6 ([`linux_v6_outcome`]), which is what it states to its clients.
#[cfg(target_os = "linux")]
async fn setup_v6(if_name: &str) -> bool {
    // Enable v6 forwarding. `accept_ra=2` so a host that forwards STILL accepts
    // Router Advertisements — otherwise `forwarding=1` downgrades RA acceptance
    // and a SLAAC/RA-configured uplink loses its OWN v6 default on the next RA,
    // killing the egress this NAT depends on (v4's `ip_forward` has no such
    // coupling). A static-v6 uplink is unaffected (no RA to lose). Leave both
    // sysctls on at teardown — another service may rely on them.
    let _ = run(vec![
        "sysctl".into(),
        "-w".into(),
        "net.ipv6.conf.all.forwarding=1".into(),
    ])
    .await;
    let _ = run(vec![
        "sysctl".into(),
        "-w".into(),
        "net.ipv6.conf.all.accept_ra=2".into(),
    ])
    .await;
    // MASQUERADE overlay-sourced v6 out the uplink. Source is the derived-v6
    // `/96` ([`OVERLAY_ULA_V6_CIDR`]) — exactly the on-link prefix, so it can't
    // over-broadly NAT a co-located non-overlay ULA (Docker/WSL2/other VPN).
    let nat6_ok = run(vec![
        "ip6tables".into(),
        "-t".into(),
        "nat".into(),
        "-A".into(),
        "POSTROUTING".into(),
        "-s".into(),
        super::router::OVERLAY_ULA_V6_CIDR.into(),
        "-j".into(),
        "MASQUERADE".into(),
    ])
    .await;
    let fwd6_out_ok = run(vec![
        "ip6tables".into(),
        "-A".into(),
        "FORWARD".into(),
        "-i".into(),
        if_name.into(),
        "-j".into(),
        "ACCEPT".into(),
    ])
    .await;
    let fwd6_ret_ok = run(vec![
        "ip6tables".into(),
        "-A".into(),
        "FORWARD".into(),
        "-o".into(),
        if_name.into(),
        "-m".into(),
        "conntrack".into(),
        "--ctstate".into(),
        "RELATED,ESTABLISHED".into(),
        "-j".into(),
        "ACCEPT".into(),
    ])
    .await;
    let rules_ok = nat6_ok && fwd6_out_ok && fwd6_ret_ok;
    let forwarding = sysctl_flag(&read_proc("/proc/sys/net/ipv6/conf/all/forwarding"));
    let uplink = has_v6_uplink(
        &read_proc("/proc/net/ipv6_route"),
        &read_proc("/proc/net/if_inet6"),
        if_name,
    );
    let served = linux_v6_outcome(rules_ok, forwarding, uplink);
    if served {
        info!(
            "overlay: exit-node IPv6 forwarding + NAT enabled; this exit states that it serves IPv6"
        );
    } else {
        info!(
            rules_ok,
            forwarding = ?forwarding,
            v6_uplink = uplink,
            "overlay: this exit does not serve IPv6 and says so — \
             clients routing through it keep v6 fail-closed"
        );
    }
    served
}

#[cfg(target_os = "windows")]
async fn setup(
    if_name: &str,
    overlay_cidrs: &[String],
    advertised_routes: &[String],
) -> (
    SetupOutcome,
    Vec<super::host_ledger::FwdTarget>,
    Vec<String>,
) {
    // P5/S3b — WinNAT (`New-NetNat`) has NO IPv6 API, so a Windows exit node
    // cannot NAT v6. #3562 — it says so (`exit_serves_v6: false`), and its
    // clients keep IPv6 fail-closed instead of sending it here to be dropped.
    // v6 exit egress is Linux's (ip6tables) and macOS's (pf NAT66, FR-97 P1b).
    info!(
        "overlay: IPv6 exit NAT unavailable on Windows (WinNAT is v4-only); this exit says so, and its clients keep v6 fail-closed"
    );
    // What an earlier router of ours still has on the host goes first.
    if something_is_owed() {
        let _ = crate::start::blocking(|| undo_what_is_owed(stop::if_index_of)).await;
    }
    // #5310 — and nothing of ours may still be at work on it, or come late: it would
    // take out what this setup makes. That is not waited for, but for the moment that
    // another router's end takes.
    let _ = tokio::time::timeout(SETUP_WAITS, WAY.clear()).await;
    // Looked at again below the lock: an undo has the lock as it blocks the way.
    let begun = SETUPS.try_read().ok().filter(|_| !WAY.is_blocked());
    let Some(_setup) = begun else {
        let not_begun = SetupFailure {
            step: SetupStep::EarlierRouter,
            detail: String::new(),
        };
        return (windows_outcome_of(Err(not_begun)), Vec::new(), Vec::new());
    };
    // Forwarding on the overlay NIC **and on the EGRESS NIC for each advertised
    // route**.
    //
    // The previous version enabled only `roomler`, on the assumption that "the
    // LAN adapter's forwarding is normally already on". That is FALSE on
    // Windows: every interface ships `Forwarding: Disabled`, and Windows only
    // forwards a packet when forwarding is enabled on BOTH the ingress and the
    // egress interface. So the subnet router accepted overlay packets and then
    // silently dropped them — peers had the OS route installed and every TCP
    // connection still timed out.
    //
    // Field-diagnosed on winhost-a 2026-08-03: `roomler` Enabled, every other NIC
    // Disabled, `Get-NetNat` healthy — the subnet router had been dead for a
    // week while the agent logged "forwarding + NAT enabled".
    //
    // The egress NIC is DERIVED PER ROUTE via `Find-NetRoute` rather than
    // hardcoded to Ethernet/Wi-Fi: a corp route is very often carried by a VPN
    // adapter (Check Point / AnyConnect WAN miniports), which is exactly the
    // deployment a subnet router exists for. Only the interfaces that actually
    // carry an advertised route are touched — still far short of "enable every
    // interface".
    //
    // The script VERIFIES the resulting state and exits non-zero on failure,
    // because `run` can only observe the PowerShell process exit code and
    // `-ErrorAction SilentlyContinue` would otherwise report success for a
    // cmdlet that never applied.
    //
    // FR-97 P0b-2b — it also reports, per interface, the adapter GUID and the
    // forwarding state it FOUND (`FWD <guid> <ifIndex> <before>`), so the
    // revert can switch off exactly what this turned on (#2077, defect 2: it
    // used to leave every interface forwarding after the router stopped).
    //
    // #3562 — and, read-only, which adapter is the overlay's (`OVERLAY
    // <ifIndex>`), which carries each route (`ROUTE <cidr> <ifIndex>`) and
    // what each adapter's forwarding reads after the set (`AFTER <ifIndex>
    // <state>`), so a failed script withdraws the offer only when the exit's
    // IPv4 is dead ([`windows_forwarding_dead`]).
    let targets = advertised_routes
        .iter()
        .map(|c| format!("'{}'", c.trim().replace('\'', "")))
        .collect::<Vec<_>>()
        .join(",");
    // Multi-org v2 — the overlay NIC is the INSTANCE adapter, not the
    // historical `roomler` literal. Quote-sanitized like `targets` (the name
    // comes from our own constants/config, but a `'` must never break out).
    let alias = if_name.trim().replace('\'', "");
    let (ran, report, forwarding) = turn_forwarding_on(vec![
        "powershell".into(),
        "-NoProfile".into(),
        "-Command".into(),
        forwarding_script(&alias, &targets, std::process::id()),
    ])
    .await;
    if ran != Ok(true) {
        warn!(
            "overlay: could not enable IPv4 forwarding on the overlay NIC and/or an \
             advertised route's egress NIC — the subnet router will accept packets and \
             drop them. Check `Get-NetIPInterface | ft ifIndex,InterfaceAlias,Forwarding`."
        );
    }
    // #3562 — withdraw only when the exit's IPv4 is dead; a subnet whose
    // egress alone refused stays degraded, as before.
    let fwd = ran.and_then(|ok| {
        let dead = || windows_forwarding_dead(&report, advertised_routes);
        (!ok).then(dead).flatten().map_or(Ok(()), Err)
    });
    // Create the NAT only if no existing WinNAT covers this prefix (Docker
    // Desktop / WSL2 also use WinNAT and overlapping prefixes are rejected).
    //
    // FR-47 P5e — one WinNAT per BLOCK, because a WinNAT instance carries
    // exactly one internal prefix. The FIRST block keeps the historical
    // unsuffixed name, so a single-block org creates the identical instance it
    // always did (and an upgrade finds its own NAT rather than orphaning one);
    // later blocks are suffixed by index.
    let names = nat_names(overlay_cidrs.len());
    // FR-97 P0b-2c — recorded, so the boot purge removes them after a crash.
    // Every name of ours, created now or found from an earlier run: only an
    // instance with OUR name is ever removed, never the one Docker or WSL
    // made for the same prefix.
    let mut held = Vec::new();
    let record = |names: &[String]| {
        if let Some(_step) = STOP.enter() {
            // One that is still to be taken out is this router's from here on.
            owed_nat().retain(|n| !names.contains(n));
            super::host_ledger::record_nat(names);
            held_nat().extend_from_slice(names);
            held = names.to_vec();
        }
    };
    let failures = create_nat(overlay_cidrs, &names, record, run_step).await;
    // One that WinNAT refused is not this router's: another may have that name.
    let_go_of_refused(&mut held, overlay_cidrs, &names, &failures);
    nat_is_settled(&held);
    // #3562 — a refused block that another ACTIVE WinNAT already translates
    // is served; read them (read-only) only when something was refused.
    let nat = if failures.is_empty() {
        Ok(())
    } else {
        let (_, active) = run_capture(vec![
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Get-NetNat -ErrorAction SilentlyContinue | Where-Object { $_.Active } | \
             ForEach-Object { $_.Name + ' ' + $_.InternalIPInterfaceAddressPrefix }"
                .into(),
        ])
        .await;
        winnat_uncovered(failures, &active)
    };
    (windows_outcome(fwd, nat), forwarding, held)
}

/// The Windows setup's forwarding script, for the overlay adapter `alias` and
/// the quoted CIDRs `targets`: see [`setup`] for what it reports.
///
/// #5050 — each adapter is named, then the daemon is looked for, then the
/// adapter is turned on. This child outlives a daemon that is ended, and an
/// adapter it then turned on would be in no ledger: the next start would take
/// its forwarding for the administrator's. The pid alone does not say it: a
/// daemon that has just ended is still listed, so `HasExited` is read, and by
/// then the pid can be another process's, so the start time is compared.
#[cfg(target_os = "windows")]
fn forwarding_script(alias: &str, targets: &str, daemon: u32) -> String {
    format!(
        "$born = (Get-Process -Id {daemon} -ErrorAction SilentlyContinue).StartTime; \
         $fail = 0; $idx = @(); \
         $o = Get-NetIPInterface -InterfaceAlias '{alias}' -AddressFamily IPv4 \
           -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if ($o) {{ $idx += $o.ifIndex; Write-Output ('OVERLAY ' + $o.ifIndex) }} \
           else {{ $fail = 1 }}; \
         foreach ($c in @({targets})) {{ \
           $ip = ($c -split '/')[0]; \
           $r = Find-NetRoute -RemoteIPAddress $ip -ErrorAction SilentlyContinue | \
             Select-Object -First 1; \
           if ($r) {{ $idx += $r.InterfaceIndex; \
             Write-Output ('ROUTE ' + $c + ' ' + $r.InterfaceIndex) }} \
         }}; \
         foreach ($i in ($idx | Select-Object -Unique)) {{ \
           $before = (Get-NetIPInterface -ifIndex $i -AddressFamily IPv4 \
             -ErrorAction SilentlyContinue | Select-Object -First 1).Forwarding; \
           $g = (Get-NetAdapter -InterfaceIndex $i -IncludeHidden \
             -ErrorAction SilentlyContinue | Select-Object -First 1).InterfaceGuid; \
           if (-not $g) {{ $g = '-' }}; \
           Write-Output ('FWD ' + $g + ' ' + $i + ' ' + $before); \
           $d = Get-Process -Id {daemon} -ErrorAction SilentlyContinue; \
           if (-not $d -or $d.HasExited -or $d.StartTime -ne $born) {{ exit 1 }}; \
           Set-NetIPInterface -ifIndex $i -AddressFamily IPv4 \
             -Forwarding Enabled -ErrorAction SilentlyContinue; \
           $after = (Get-NetIPInterface -ifIndex $i -AddressFamily IPv4 \
             -ErrorAction SilentlyContinue | Select-Object -First 1).Forwarding; \
           if ($after -ne 'Enabled') {{ $fail = 1 }}; \
           Write-Output ('AFTER ' + $i + ' ' + $after) \
         }}; \
         exit $fail"
    )
}

/// One WinNAT instance a block, by its name in `names`. Returns the blocks
/// WinNAT refused, each with its reason.
///
/// #5050 — `record` puts the names in the ledger before the first `step`: a
/// stop or a crash while `New-NetNat` runs left one that nothing knew of.
#[cfg(any(target_os = "windows", test))]
async fn create_nat<F: Future<Output = Result<(), String>>>(
    overlay_cidrs: &[String],
    names: &[String],
    record: impl FnOnce(&[String]),
    step: impl Fn(Vec<String>) -> F,
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    record(names);
    for (cidr, name) in overlay_cidrs.iter().zip(names) {
        // FR-97 P0b-2b — `-ErrorAction Stop` and the message on stderr, so
        // `run` logs WHY WinNAT refused (an overlapping prefix from Docker
        // or WSL, a missing class) rather than a bare failure. #3562 — and
        // that message is the withdrawal's reason.
        let r = step(vec![
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!(
                "if (-not (Get-NetNat -ErrorAction SilentlyContinue | \
                 Where-Object {{ $_.InternalIPInterfaceAddressPrefix -eq '{cidr}' }})) {{ \
                 try {{ New-NetNat -Name {name} \
                   -InternalIPInterfaceAddressPrefix '{cidr}' -ErrorAction Stop | Out-Null }} \
                 catch {{ [Console]::Error.WriteLine('New-NetNat {name}: ' + \
                   $_.Exception.Message); exit 1 }} }}"
            ),
        ])
        .await;
        if let Err(e) = r {
            failures.push((cidr.clone(), e));
        }
    }
    failures
}

/// The WinNAT instance names for `blocks` overlay blocks: the historical
/// unsuffixed name first, later blocks suffixed by index (FR-47 P5e).
#[cfg(target_os = "windows")]
fn nat_names(blocks: usize) -> Vec<String> {
    (0..blocks.max(1))
        .map(|i| {
            if i == 0 {
                NAT_NAME.to_string()
            } else {
                format!("{NAT_NAME}-{i}")
            }
        })
        .collect()
}

/// FR-97 P0b-2c — the WinNAT half of [`super::host_ledger::purge`]: remove
/// the instances a router of ours left (by name, and only names like ours).
/// Returns those that are still to be taken out ([`OWED_NAT`]): the ledger keeps
/// them. No-op off Windows, and for an empty list. An exit's: a start goes on beside
/// it ([`owe_an_earlier_runs`]).
pub(crate) fn remove_nat_instances(names: &[String]) -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let names: Vec<String> = names
            .iter()
            .filter(|n| super::host_ledger::is_nat_name(n))
            .cloned()
            .collect();
        if names.is_empty() {
            return names;
        }
        warn!(
            instances = ?names,
            "overlay: a router left its WinNAT instance (an exit that skipped its revert) — \
             removing it"
        );
        if let Err(e) = take_nat_out(&names) {
            owe_nat(&names, &e);
            return names;
        }
        nat_is_settled(&names);
        Vec::new()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = names;
        Vec::new()
    }
}

/// Take the instances `names` out. An error where Windows has not said that they are
/// gone (#5310): the program was not started, was ended, or read one of them back.
#[cfg(target_os = "windows")]
fn take_nat_out(names: &[String]) -> std::io::Result<()> {
    let script = stop::undo_script(&[], names, None);
    match undo::powershell(&script, undo::BOUND, || STOP.is_stopping())? {
        undo::Ended::ByItself(Some(0)) => Ok(()),
        undo::Ended::ByItself(Some(stop::AN_INSTANCE_STAYS)) => {
            Err(std::io::Error::other("Windows still has them"))
        }
        undo::Ended::ByItself(_) => Err(std::io::Error::other(
            "Windows did not say whether they are gone",
        )),
        ended => Err(was_ended(ended)),
    }
}

/// A PowerShell of ours that did not end by itself, as the error that the callers of
/// one know. What it was to undo may still come: the way is blocked ([`undo::Way`]).
#[cfg(target_os = "windows")]
fn was_ended(ended: undo::Ended) -> std::io::Error {
    use std::io::{Error, ErrorKind};
    if ended == undo::Ended::WithTheDaemon {
        return Error::new(ErrorKind::Interrupted, STOPPING);
    }
    WAY.unanswered();
    Error::new(ErrorKind::TimedOut, "PowerShell did not end, and was ended")
}

#[cfg(target_os = "windows")]
fn owed_nat() -> std::sync::MutexGuard<'static, Vec<String>> {
    OWED_NAT.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(target_os = "windows")]
fn held_nat() -> std::sync::MutexGuard<'static, Vec<String>> {
    HELD_NAT.lock().unwrap_or_else(|e| e.into_inner())
}

/// A router no longer relies on these.
#[cfg(target_os = "windows")]
fn let_go_of_nat(names: &[String]) {
    let mut held = held_nat();
    for name in names {
        if let Some(at) = held.iter().position(|n| n == name) {
            held.swap_remove(at);
        }
    }
}

/// A setup lets go of the instances in `held` that WinNAT refused it.
#[cfg(target_os = "windows")]
fn let_go_of_refused(
    held: &mut Vec<String>,
    overlay_cidrs: &[String],
    names: &[String],
    failures: &[(String, String)],
) {
    for (cidr, name) in overlay_cidrs.iter().zip(names) {
        if failures.iter().any(|(refused, _)| refused == cidr) && held.contains(name) {
            held.retain(|n| n != name);
            let_go_of_nat(std::slice::from_ref(name));
        }
    }
}

/// The instances that are still to be taken out, but for those a router has again:
/// that one's end has them.
#[cfg(target_os = "windows")]
fn nat_to_take_out() -> Vec<String> {
    let mut names = owed_nat().clone();
    names.retain(|n| !held_nat().contains(n));
    names
}

/// Nothing of these instances is still to be taken out: they are gone, or a router
/// relies on them.
#[cfg(target_os = "windows")]
fn nat_is_settled(names: &[String]) {
    owed_nat().retain(|n| !names.contains(n));
    said_nat().retain(|n| !names.contains(n));
}

#[cfg(target_os = "windows")]
fn said_nat() -> std::sync::MutexGuard<'static, Vec<String>> {
    SAID_NAT.lock().unwrap_or_else(|e| e.into_inner())
}

/// These instances are still to be taken out: `e` says why.
#[cfg(target_os = "windows")]
fn owe_nat(names: &[String], e: &std::io::Error) {
    say_nat_stays(names, e);
    {
        let mut owed = owed_nat();
        owed.retain(|n| !names.contains(n));
        owed.extend(names.iter().cloned());
    }
    try_again_later();
}

/// Said once, not at each later try.
#[cfg(target_os = "windows")]
fn say_nat_stays(names: &[String], e: &std::io::Error) {
    // Not as the daemon stops: the stop's own revert has it then.
    if e.kind() == std::io::ErrorKind::Interrupted {
        return;
    }
    let first = {
        let mut said = said_nat();
        let before = said.len();
        for name in names {
            if !said.contains(name) {
                said.push(name.clone());
            }
        }
        said.len() > before
    };
    if first {
        warn!(instances = ?names, %e, "overlay: our WinNAT instances are still to be taken out; this is tried again");
    }
}

/// IPv4 forwarding off on `identities`, which the ledger keeps until then: off now,
/// or [`try_again_later`]. Returns whether it is off.
#[cfg(target_os = "windows")]
fn switch_off_or_owe(identities: &[String]) -> bool {
    let holds = || FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut holds = holds();
        holds.owe(identities);
        super::host_ledger::record_forwarding(holds.forwarding_guids());
    }
    if let Err(e) = restore_forwarding(identities) {
        say_forwarding_stays(identities, &e);
        try_again_later();
        return false;
    }
    let mut holds = holds();
    holds.settle(identities);
    super::host_ledger::record_forwarding(holds.forwarding_guids());
    true
}

/// FR-97 P0b-2c — our own adapter `if_index` came up forwarding, with no router yet:
/// a run that ended without its router's revert. Off again, now or as soon as it can
/// be. Returns whether it is off now.
#[cfg(target_os = "windows")]
pub(crate) fn adapter_came_up_forwarding(if_index: u32, guid: &str) -> bool {
    let id = if super::host_ledger::is_guid(guid) {
        format!("guid:{guid}")
    } else {
        format!("if:{if_index}")
    };
    // By its index where it has one: that is there at once.
    let now = if if_index != 0 {
        format!("if:{if_index}")
    } else {
        id.clone()
    };
    let off = restore_forwarding(&[now]);
    let ids = [id];
    {
        // The purge before this did not find the adapter, and may owe it.
        let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
        if off.is_ok() {
            holds.settle(&ids);
        } else {
            holds.owe(&ids);
        }
        super::host_ledger::record_forwarding(holds.forwarding_guids());
    }
    if let Err(e) = &off {
        say_forwarding_stays(&ids, e);
        try_again_later();
    }
    off.is_ok()
}

/// Said once, not at each later try.
#[cfg(target_os = "windows")]
fn say_forwarding_stays(identities: &[String], e: &std::io::Error) {
    if e.kind() == std::io::ErrorKind::Interrupted {
        return;
    }
    warn!(
        interfaces = ?identities, %e,
        "overlay: IPv4 forwarding is still to be switched back off where the router had \
         turned it on; this is tried again"
    );
}

/// Windows has answered for `identities`: nobody switches them off any more, and the
/// ledger lets go of them.
#[cfg(target_os = "windows")]
fn forwarding_is_settled(identities: &[String]) {
    let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
    holds.answered(identities);
    super::host_ledger::record_forwarding(holds.forwarding_guids());
}

/// #5310 — Windows did not say whether `identities` are off. Returns those that nobody
/// asks for any more (`ForwardingHolds::unanswered`): the ledger lets go of them.
#[cfg(target_os = "windows")]
fn forwarding_is_unknown(identities: &[String]) -> Vec<String> {
    let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
    let enough = holds.unanswered(identities);
    super::host_ledger::record_forwarding(holds.forwarding_guids());
    enough
}

/// The commands by which a person switches these interfaces off.
#[cfg(target_os = "windows")]
fn switch_off_by_hand(if_indexes: &[u32]) -> Vec<String> {
    let command =
        |i| format!("Set-NetIPInterface -ifIndex {i} -AddressFamily IPv4 -Forwarding Disabled");
    if_indexes.iter().map(command).collect()
}

/// The interfaces that are still to be switched off and are there now. One that is
/// away waits for the next purge or stop.
#[cfg(target_os = "windows")]
fn owed_forwarding(if_index_of: impl Fn(&str) -> Option<u32>) -> Vec<String> {
    let mut owed = FORWARDING.lock().unwrap_or_else(|e| e.into_inner()).owed();
    owed.retain(|id| {
        let here = stop::here_and_gone(std::slice::from_ref(id), &if_index_of).0;
        !here.is_empty()
    });
    owed
}

/// #5310 — whether something of a router is still to be undone that can be undone now.
#[cfg(target_os = "windows")]
fn something_is_owed() -> bool {
    !(nat_to_take_out().is_empty() && owed_forwarding(stop::if_index_of).is_empty())
}

/// #5310 — whether something that an earlier router left has to go before this host is
/// asked for a new one. Its undoing starts PowerShell, so it is made beside the start.
fn an_earlier_router_is_there() -> bool {
    #[cfg(target_os = "windows")]
    return WAY.is_blocked() || something_is_owed();
    #[cfg(not(target_os = "windows"))]
    false
}

/// #5310 — a PowerShell of ours is at work on an earlier router, or did not answer: no
/// router is set up beside it.
fn way_is_blocked() -> bool {
    #[cfg(target_os = "windows")]
    return WAY.is_blocked();
    #[cfg(not(target_os = "windows"))]
    false
}

/// #5310 — whatever blocks the way is tried again, also where no thread was to be had
/// for it before.
fn see_that_it_is_undone() {
    #[cfg(target_os = "windows")]
    {
        let at_work = undoing().is_some();
        if !at_work && something_is_owed() {
            try_again_later();
        } else if !at_work {
            WAY.ended_by_itself();
        }
    }
}

/// #5310 — ends as soon as a router may be set up.
pub(crate) async fn way_is_clear() {
    #[cfg(target_os = "windows")]
    WAY.clear().await;
}

/// #5310 — whether a node that offers `advertised` is behind such an undo, so that its
/// first join waits for it. One that is no router waits for nothing.
pub(crate) fn joins_behind_an_undo(advertised: &[String], netstack: bool) -> bool {
    !advertised.is_empty() && !netstack && way_is_blocked()
}

/// #5310 — the longest that join waits. On an idle PC an undo takes 1 to 9 s; one that is
/// slower must not hold the mesh back for long.
const JOIN_WAITS: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(test)]
tokio::task_local! {
    /// The tests' [`JOIN_WAITS`].
    pub(crate) static TESTS_JOIN_WAITS: std::time::Duration;
}

pub(crate) fn join_waits() -> std::time::Duration {
    #[cfg(test)]
    if let Ok(waits) = TESTS_JOIN_WAITS.try_with(|waits| *waits) {
        return waits;
    }
    JOIN_WAITS
}

/// #5310 — how long a setup waits for a PowerShell of ours that is at work.
#[cfg(target_os = "windows")]
const SETUP_WAITS: std::time::Duration = std::time::Duration::from_secs(10);

/// What came of a try ([`undo_what_is_owed`]).
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tried {
    /// Nothing is owed any more that can be undone now.
    Done,
    /// It was not started: a router is being set up, the daemon stops, or the program
    /// is in use.
    NotStarted,
    /// Windows did not do it, or did not answer.
    Failed,
}

#[cfg(target_os = "windows")]
impl Tried {
    /// The most between two tries. One that Windows fails is no better soon.
    fn waits(self) -> std::time::Duration {
        match self {
            Self::Failed => NAT_RETRY_CAP,
            _ => crate::start::Again::MOST,
        }
    }
}

/// Once more what a revert could not undo, in one PowerShell. Not while a router is
/// being set up, and not once a stop has begun, whose own revert has it all.
///
/// #5310 — it is done only where Windows has read it back so, and until then the ledger
/// has it. A setup waits meanwhile ([`undo::Way`]).
#[cfg(target_os = "windows")]
fn undo_what_is_owed(if_index_of: impl Fn(&str) -> Option<u32>) -> Tried {
    let Ok(no_setup) = SETUPS.try_write() else {
        return Tried::NotStarted;
    };
    let nat = nat_to_take_out();
    let mut forwards = owed_forwarding(&if_index_of);
    if nat.is_empty() && forwards.is_empty() {
        WAY.ended_by_itself();
        return Tried::Done;
    }
    let Some(_step) = STOP.enter() else {
        return Tried::NotStarted;
    };
    let Some(at_work) = WAY.at_work() else {
        return Tried::NotStarted;
    };
    // A setup sees that from here on, and may begin as soon as it is over.
    drop(no_setup);
    let from = std::time::Instant::now();
    let (mut indexes, _) = stop::here_and_gone(&forwards, &if_index_of);
    let script = stop::undo_script(&indexes, &nat, None);
    let ran = undo::powershell(&script, undo::BOUND, || STOP.is_stopping());
    let elapsed_ms = from.elapsed().as_millis() as u64;
    let mut is_undone = "is NOT undone";
    let why = match ran {
        Ok(undo::Ended::ByItself(Some(code @ (0 | stop::FORWARDS_AGAIN)))) => {
            if code != 0 {
                // We switched it off, and it is on: somebody else's now.
                warn!(
                    interfaces = ?forwards,
                    "overlay: IPv4 forwarding was switched off where an earlier router of ours \
                     had turned it on, and it is on again: another program or an administrator \
                     does that, and it stays"
                );
            }
            nat_is_settled(&nat);
            super::host_ledger::forget_nat(&nat);
            forwarding_is_settled(&forwards);
            WAY.ended_by_itself();
            info!(
                elapsed_ms, instances = ?nat, interfaces = ?forwards,
                "overlay: what an earlier router of ours had left is undone now"
            );
            return Tried::Done;
        }
        Ok(undo::Ended::WithTheDaemon) => return Tried::NotStarted,
        Ok(undo::Ended::AtItsBound) => {
            WAY.unanswered();
            "Windows did not answer, and the PowerShell that asked was ended"
        }
        Ok(undo::Ended::ByItself(Some(stop::AN_INSTANCE_STAYS))) => {
            // It asks for that before it takes an instance out. Asked for again at each
            // later try, it would switch off what another program has turned on since.
            forwarding_is_settled(&forwards);
            if !forwards.is_empty() {
                info!(
                    interfaces = ?forwards,
                    "overlay: IPv4 forwarding was switched off once where an earlier router of \
                     ours had turned it on; whoever turns it on from here on keeps it"
                );
            }
            WAY.ended_by_itself();
            if nat.is_empty() {
                return Tried::Done;
            }
            forwards.clear();
            indexes.clear();
            "Windows still has a WinNAT instance of it"
        }
        Ok(undo::Ended::ByItself(_)) => {
            // Nothing was read back, as on a computer that is still booting. So nothing may
            // have been switched off either, and that is tried again, three times in all.
            WAY.ended_by_itself();
            let enough = forwarding_is_unknown(&forwards);
            if !enough.is_empty() {
                let (indexes, _) = stop::here_and_gone(&enough, &if_index_of);
                warn!(
                    interfaces = ?enough, by_hand = %switch_off_by_hand(&indexes).join("; "),
                    "overlay: Windows was asked three times to switch IPv4 forwarding off where an \
                     earlier router of ours had turned it on, and did not say whether it is off. \
                     It is not asked again; to be sure, run the commands in `by_hand` in a \
                     PowerShell as administrator (#5310)"
                );
            }
            forwards.retain(|id| !enough.contains(id));
            if nat.is_empty() && forwards.is_empty() {
                return Tried::Done;
            }
            (indexes, _) = stop::here_and_gone(&forwards, &if_index_of);
            is_undone = "may not be undone";
            "Windows did not say what is left of it"
        }
        Err(e) => {
            WAY.ended_by_itself();
            say_nat_stays(&nat, &e);
            return Tried::NotStarted;
        }
    };
    drop(at_work);
    let until_then = if WAY.is_blocked() {
        "this device offers no route"
    } else if nat.is_empty() {
        "this computer may go on forwarding"
    } else {
        "Windows may refuse this device's own NAT"
    };
    let by_hand: Vec<String> = nat
        .iter()
        .map(|n| format!("Remove-NetNat -Name {n} -Confirm:$false"))
        .chain(switch_off_by_hand(&indexes))
        .collect();
    warn!(
        elapsed_ms, instances = ?nat, interfaces = ?forwards, why, by_hand = %by_hand.join("; "),
        "overlay: what an earlier router of ours left {is_undone}; it is tried again, less \
         often each time, and until then {until_then}. To end it now, run the commands in `by_hand` \
         in a PowerShell as administrator, or restart Windows (#5310)"
    );
    Tried::Failed
}

/// #5310 — what an earlier run's router left, as the start's ledger has it: owed from
/// here on, and no router is set up before Windows has answered for it. Returns what
/// the ledger keeps: the names that are ours, and the adapters.
pub(crate) fn owe_an_earlier_runs(
    names: &[String],
    guids: &[String],
) -> (Vec<String>, Vec<String>) {
    #[cfg(target_os = "windows")]
    {
        let mut nat = names.to_vec();
        nat.retain(|n| super::host_ledger::is_nat_name(n));
        *owed_nat() = nat.clone();
        let mut ids = guids.to_vec();
        ids.retain(|g| super::host_ledger::is_guid(g));
        let ids: Vec<String> = ids.iter().map(|g| format!("guid:{g}")).collect();
        let kept = {
            let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
            holds.owe(&ids);
            holds.forwarding_guids()
        };
        let away = stop::here_and_gone(&ids, stop::if_index_of).1;
        if !away.is_empty() {
            info!(
                adapters = ?away,
                "overlay: an adapter that an earlier run set to forward IPv4 is not there now; the \
                 ledger keeps it until it is back (#5050)"
            );
        }
        if something_is_owed() {
            WAY.blocked_by_an_earlier_run();
            warn!(
                instances = ?nat, adapters = ?kept,
                "overlay: a router left its WinNAT instance or IPv4 forwarding (an exit that \
                 skipped its revert) — undoing it beside the start; no route is offered until \
                 Windows has (#5310)"
            );
        }
        (nat, kept)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (names, guids);
        (Vec::new(), Vec::new())
    }
}

/// #5310 — begin to undo that, on a thread of its own. Returns at once.
pub(crate) fn undo_an_earlier_runs() {
    #[cfg(target_os = "windows")]
    if WAY.is_an_earlier_runs() && !undo_later(true) {
        // No thread to be had. The first setup tries it itself.
        WAY.ended_by_itself();
    }
}

/// Something of a router is still to be undone ([`OWED_NAT`], `ForwardingHolds::owe`):
/// one thread tries it again, less often each time ([`crate::start::Again`]), until it
/// is done or the daemon stops. Returns at once.
///
/// One that is at work starts from the first wait again: what is owed now is new.
#[cfg(target_os = "windows")]
fn try_again_later() {
    undo_later(false);
}

/// The thread of [`try_again_later`]. Its first try is made `at_once`, or waits as each
/// later one does. Returns whether it is at work.
#[cfg(target_os = "windows")]
fn undo_later(at_once: bool) -> bool {
    let mut now = undoing();
    if now.is_some() {
        *now = Some(true);
        return true;
    }
    let begun = crate::start::later("router-undo", move |waits| {
        undo_until_none_is_owed(stop::if_index_of, waits, at_once);
    });
    *now = begun.then_some(false);
    begun
}

/// The thread of [`try_again_later`]: `None` where none is at work, and whether
/// something is newly owed since it looked.
#[cfg(target_os = "windows")]
fn undoing() -> std::sync::MutexGuard<'static, Option<bool>> {
    static UNDOING: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);
    UNDOING.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(target_os = "windows")]
fn undo_until_none_is_owed(
    if_index_of: impl Fn(&str) -> Option<u32>,
    waits: impl Fn(std::time::Duration),
    mut at_once: bool,
) {
    use std::time::{Duration, Instant};
    /// How soon this sees that something is newly owed.
    const LOOKS_EVERY: Duration = Duration::from_secs(5);
    let mut most = crate::start::Again::MOST;
    let mut again = crate::start::Again::default();
    loop {
        let mut left = if std::mem::take(&mut at_once) {
            Duration::ZERO
        } else {
            again.not_started(Instant::now(), most)
        };
        while !left.is_zero() {
            let part = left.min(LOOKS_EVERY);
            waits(part);
            left -= part;
            if undoing().replace(false) == Some(true) {
                again.over();
                left = again.not_started(Instant::now(), most);
            }
        }
        most = undo_what_is_owed(&if_index_of).waits();
        // ⚠️ Before the lock below, never inside it: a router's end has a step while
        // it asks for that lock.
        let stopping = STOP.enter().is_none();
        // Asked under the lock: what is owed from here on finds this thread still at
        // work, or none.
        let mut now = undoing();
        let none = nat_to_take_out().is_empty() && owed_forwarding(&if_index_of).is_empty();
        if none || stopping {
            *now = None;
            // An adapter that is gone has taken its forwarding along.
            if none {
                WAY.ended_by_itself();
            }
            return;
        }
    }
}

/// FR-97 P0b-2b — switch IPv4 forwarding back off on the given interfaces:
/// GUID identities through their adapter, `if:` ones by index. Synchronous,
/// because `Drop` and the boot purge both call it with no runtime. Also the
/// adapter bring-up's (P0b-2c), for an adapter that came up forwarding.
/// An error where the program for it was not started, which leaves them as they are, or
/// was ended: at its bound, or with the daemon (#5310).
#[cfg(target_os = "windows")]
fn restore_forwarding(identities: &[String]) -> std::io::Result<()> {
    let guids: Vec<String> = identities
        .iter()
        .filter_map(|id| id.strip_prefix("guid:"))
        .filter(|g| super::host_ledger::is_guid(g))
        .map(|g| format!("'{g}'"))
        .collect();
    let indexes: Vec<String> = identities
        .iter()
        .filter_map(|id| id.strip_prefix("if:"))
        .filter_map(|i| i.parse::<u32>().ok())
        .map(|i| i.to_string())
        .collect();
    if guids.is_empty() && indexes.is_empty() {
        return Ok(());
    }
    let script = format!(
        "foreach ($g in @({guids})) {{ \
           $a = Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue | \
             Where-Object {{ $_.InterfaceGuid -eq $g }} | Select-Object -First 1; \
           if ($a) {{ Set-NetIPInterface -ifIndex $a.ifIndex -AddressFamily IPv4 \
             -Forwarding Disabled -ErrorAction SilentlyContinue }} \
         }}; \
         foreach ($i in @({indexes})) {{ \
           Set-NetIPInterface -ifIndex $i -AddressFamily IPv4 -Forwarding Disabled \
             -ErrorAction SilentlyContinue \
         }}",
        guids = guids.join(","),
        indexes = indexes.join(","),
    );
    let ended = undo::powershell(&script, undo::BOUND, || STOP.is_stopping())?;
    if !matches!(ended, undo::Ended::ByItself(_)) {
        return Err(was_ended(ended));
    }
    info!(
        interfaces = identities.len(),
        "overlay: IPv4 forwarding switched back off where the router had turned it on"
    );
    Ok(())
}

/// FR-97 P0b-2b — the forwarding half of [`super::host_ledger::purge`]:
/// switch forwarding back off on every adapter (by GUID) the ledger says a
/// run turned on and never released. Returns those that are still to be switched
/// off, because their adapter is not there (#5050) or because the program was not
/// started: the ledger keeps them, and the holds too, since every router's
/// record is written from those. No-op off Windows, and for an empty list.
pub(crate) fn restore_forwarding_guids(guids: &[String]) -> Vec<String> {
    #[cfg(target_os = "windows")]
    return restore_forwarding_by(guids, stop::if_index_of);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = guids;
        Vec::new()
    }
}

/// [`restore_forwarding_guids`], with the adapters' indexes given.
#[cfg(target_os = "windows")]
fn restore_forwarding_by(
    guids: &[String],
    if_index_of: impl Fn(&str) -> Option<u32>,
) -> Vec<String> {
    {
        if guids.is_empty() {
            return Vec::new();
        }
        let ids: Vec<String> = guids.iter().map(|g| format!("guid:{g}")).collect();
        let (here, away) = stop::here_and_gone(&ids, if_index_of);
        let mut left = away.clone();
        if !here.is_empty() {
            warn!(
                interfaces = ?here,
                "overlay: a router left IPv4 forwarding on (an exit that skipped its revert) — \
                 switching it back off"
            );
            let here: Vec<String> = here.iter().map(|i| format!("if:{i}")).collect();
            if let Err(e) = restore_forwarding(&here) {
                say_forwarding_stays(&here, &e);
                left = guids.to_vec();
            }
        }
        if !away.is_empty() {
            info!(
                adapters = ?away,
                "overlay: an adapter that an earlier run set to forward IPv4 is not there now; the \
                 ledger keeps it until it is back (#5050)"
            );
        }
        let owed: Vec<String> = left.iter().map(|g| format!("guid:{g}")).collect();
        let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
        holds.settle(&ids);
        holds.owe(&owed);
        drop(holds);
        if left.len() > away.len() {
            try_again_later();
        }
        left
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
async fn setup(
    _if_name: &str,
    _overlay_cidrs: &[String],
    _advertised_routes: &[String],
) -> SetupOutcome {
    SetupOutcome {
        v4: Err(SetupFailure {
            step: SetupStep::Nat,
            detail: "this platform has no NAT arm".into(),
        }),
        v6: false,
    }
}

impl Drop for SubnetRouterGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // #5050 — once the daemon is stopping, the stop's own revert has all
        // this ([`note_stopping`]).
        #[cfg(target_os = "windows")]
        let Some(_step) = STOP.enter() else {
            return;
        };
        // FR-97 P1b — the anchor, the pf tokens, then forwarding as found.
        #[cfg(target_os = "macos")]
        if let Some(serve) = self.pf.take() {
            serve.stop();
        }
        // `Drop` can't await — revert synchronously via blocking `Command`.
        #[cfg(target_os = "linux")]
        {
            // FR-47 P5e — one `-D` per block, mirroring `setup`'s one `-A` per
            // block. Deleting a rule that is not there is a harmless no-op, so
            // a partially-applied ruleset still reverts cleanly.
            for cidr in &self.overlay_cidrs {
                let _ = std::process::Command::new("iptables")
                    .args([
                        "-t",
                        "nat",
                        "-D",
                        "POSTROUTING",
                        "-s",
                        cidr,
                        "-j",
                        "MASQUERADE",
                    ])
                    .output();
            }
            // Mirror the P5/A4 FORWARD ACCEPT rules from `setup`.
            let _ = std::process::Command::new("iptables")
                .args(["-D", "FORWARD", "-i", &self.if_name, "-j", "ACCEPT"])
                .output();
            let _ = std::process::Command::new("iptables")
                .args([
                    "-D",
                    "FORWARD",
                    "-o",
                    &self.if_name,
                    "-m",
                    "conntrack",
                    "--ctstate",
                    "RELATED,ESTABLISHED",
                    "-j",
                    "ACCEPT",
                ])
                .output();
            // P5/S3b — mirror the v6 rules from `setup_v6` (idempotent `-D`;
            // reverting an absent rule on a v4-only exit is a harmless no-op). The
            // forwarding/accept_ra sysctls are left on, like v4's `ip_forward`.
            let _ = std::process::Command::new("ip6tables")
                .args([
                    "-t",
                    "nat",
                    "-D",
                    "POSTROUTING",
                    "-s",
                    super::router::OVERLAY_ULA_V6_CIDR,
                    "-j",
                    "MASQUERADE",
                ])
                .output();
            let _ = std::process::Command::new("ip6tables")
                .args(["-D", "FORWARD", "-i", &self.if_name, "-j", "ACCEPT"])
                .output();
            let _ = std::process::Command::new("ip6tables")
                .args([
                    "-D",
                    "FORWARD",
                    "-o",
                    &self.if_name,
                    "-m",
                    "conntrack",
                    "--ctstate",
                    "RELATED,ESTABLISHED",
                    "-j",
                    "ACCEPT",
                ])
                .output();
        }
        #[cfg(target_os = "windows")]
        {
            // FR-47 P5e — remove one instance per block, matching `setup`'s
            // naming (first unsuffixed, later ones `-1`, `-2`, …). Removing an
            // absent NAT is a no-op, so a partial setup still reverts.
            //
            // One that another router of ours has stays: that one's end takes it out.
            let_go_of_nat(&self.nat);
            let mut names = nat_names(self.overlay_cidrs.len());
            names.retain(|n| !held_nat().contains(n));
            let nat_out = if names.is_empty() {
                Ok(())
            } else {
                take_nat_out(&names)
            };
            // FR-97 P0b-2c — gone, so the boot purge has none to remove. One that
            // is not gone stays recorded, and is tried again.
            match &nat_out {
                Ok(()) => {
                    nat_is_settled(&names);
                    super::host_ledger::forget_nat(&names);
                }
                Err(e) => owe_nat(&names, e),
            }
            // FR-97 P0b-2b — then forwarding: this router's holds go, and the
            // last holder of an interface we turned on switches it back off
            // (#2077, defect 2). The ledger follows once it is off, so a crash
            // after that has nothing left to restore.
            let restore: Vec<String> = {
                let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
                self.forwarding
                    .iter()
                    .filter(|t| holds.release(&t.identity))
                    .map(|t| t.identity.clone())
                    .collect()
            };
            if !(switch_off_or_owe(&restore) && nat_out.is_ok()) {
                return;
            }
        }
        info!(
            if_name = %self.if_name,
            overlay_cidrs = ?self.overlay_cidrs,
            "overlay: subnet-router forwarding/NAT reverted"
        );
    }
}

/// Run an OS command off the async reactor (`std::process` in a blocking task —
/// avoids tokio's `process` feature). `true` on exit 0, else logs stderr.
/// #3562 — Linux only now: Windows keeps each step's reason ([`run_step`]).
#[cfg(target_os = "linux")]
async fn run(args: Vec<String>) -> bool {
    run_step(args).await.is_ok()
}

/// #3562 — run an OS command off the async reactor, keeping why it failed:
/// the first non-empty line of its stderr, bounded as a probe's is
/// (`probe_cmd`), so a withdrawal names the failing command's own words.
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn run_step(args: Vec<String>) -> Result<(), String> {
    crate::start::blocking(move || {
        #[cfg(target_os = "windows")]
        let Some(_step) = STOP.enter() else {
            return Err(STOPPING.into());
        };
        let prog = args[0].clone();
        match crate::start::output_kept(&mut hidden_command(&args)) {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                warn!(%prog, stderr = %stderr.trim(),
                    "overlay: subnet-router command failed");
                Err(stderr
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(|l| l.chars().take(REASON_MAX).collect())
                    .unwrap_or_else(|| format!("{prog} exited with {}", o.status)))
            }
            Err(e) => {
                warn!(%prog, %e, "overlay: subnet-router command spawn failed");
                Err(format!("{prog} could not start: {e}"))
            }
        }
    })
    .await
    .unwrap_or_else(|e| Err(format!("the setup task failed: {e}")))
}

/// FR-97 P0b-2b — [`run_step`]'s command run, keeping stdout: `(exit 0, stdout)`. The forwarding
/// setup reports what it found on stdout, and a failed run still reports the
/// interfaces it touched, which the revert needs. #3562 — Linux reads the
/// FORWARD chain's policy with it.
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn run_capture(args: Vec<String>) -> (bool, String) {
    crate::start::blocking(move || {
        let prog = args[0].clone();
        match crate::start::output_kept(&mut hidden_command(&args)) {
            Ok(o) => {
                if !o.status.success() {
                    warn!(%prog, stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                        "overlay: subnet-router command failed");
                }
                (
                    o.status.success(),
                    String::from_utf8_lossy(&o.stdout).into_owned(),
                )
            }
            Err(e) => {
                warn!(%prog, %e, "overlay: subnet-router command spawn failed");
                (false, String::new())
            }
        }
    })
    .await
    .unwrap_or((false, String::new()))
}

/// #5050 — why a setup's step was not taken.
#[cfg(target_os = "windows")]
const STOPPING: &str = "the daemon is stopping";

/// #5050 — the Windows forwarding script, as one step on the host. Each
/// interface is held and recorded as the script names it, which is before it
/// turns it on, so whatever ends the daemon after that finds it in the ledger.
/// Held whether or not it ends up Enabled: a partial setup still needs its
/// partial revert. Returns whether the script left with 0, or why it did not
/// run, what it wrote, and what is held.
#[cfg(target_os = "windows")]
async fn turn_forwarding_on(
    args: Vec<String>,
) -> (
    Result<bool, String>,
    String,
    Vec<super::host_ledger::FwdTarget>,
) {
    crate::start::blocking(move || {
        let Some(_step) = STOP.enter() else {
            info!(why = STOPPING, "overlay: IPv4 forwarding not turned on");
            return (Err(STOPPING.into()), String::new(), Vec::new());
        };
        let mut held = Vec::new();
        let run = stop::run_by_line(hidden_command(&args), |line| {
            for t in super::host_ledger::parse_forwarding_report(line) {
                let mut holds = FORWARDING.lock().unwrap_or_else(|e| e.into_inner());
                holds.hold(&t);
                super::host_ledger::record_forwarding(holds.forwarding_guids());
                held.push(t);
            }
        });
        let (ran, report) = match run {
            Ok((ok, report, stderr)) => {
                if !ok {
                    warn!(prog = %args[0], stderr = %stderr.trim(),
                        "overlay: subnet-router command failed");
                }
                (Ok(ok), report)
            }
            Err(e) => {
                warn!(prog = %args[0], %e, "overlay: subnet-router command spawn failed");
                let why = format!("{} could not start: {e}", args[0]);
                (Err(why), String::new())
            }
        };
        (ran, report, held)
    })
    .await
    .unwrap_or_else(|e| {
        let why = format!("the setup task failed: {e}");
        (Err(why), String::new(), Vec::new())
    })
}

/// #5050 — the daemon is stopping, and every router of this process ends with
/// it: undo what they turned on NOW, on a thread of its own, and let no setup
/// turn on more. Returns at once. The first thing a stop does
/// (`roomlerd::note_stopping`): the routers' own reverts come only as the
/// runtime is let go, where its budget cut them off.
///
/// Windows only. Linux and macOS revert as before: their steps are not
/// PowerShell, and end inside the budget.
///
/// ⚠️ Never undone, as `netstate::note_stopping`: every caller ends the
/// process.
pub fn note_stopping() {
    #[cfg(target_os = "windows")]
    STOP.begin(stop::revert);
}

/// #5050 — how long an exit waits for the revert its stop began. A setup step on
/// its way comes before that revert, and one whose PowerShell never answers
/// held the exit until the thread watchdog ended it, 60 to 90 s on. A start's
/// purge, the same work the slow way, took 9 s on the laptop the issue was read
/// on. Past the 8 s a service stop has in all, so only an exit of the worker's
/// own reaches this.
#[cfg(target_os = "windows")]
const STOP_REVERT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// #5050 — wait for the revert a stop began, if one did: the purge that runs
/// as the process ends must find the ledger as that revert leaves it. Returns
/// `false` where the router's state may still be on the host, or the revert is
/// still at work on it: then it is the next start's to undo.
///
/// #5310 — so is what an earlier run left, where Windows has not answered for it yet:
/// an exit begins no second PowerShell for that, and the first ends with this process.
pub(crate) fn wait_for_stop_revert() -> bool {
    #[cfg(target_os = "windows")]
    let undone = STOP.wait(STOP_REVERT_WAIT) && !WAY.is_an_earlier_runs();
    #[cfg(not(target_os = "windows"))]
    let undone = true;
    undone
}

/// A router's end while the program that undoes it cannot be started. Stand-ins
/// alone: no program of the system runs, and the ledger is this process's.
#[cfg(all(test, target_os = "windows"))]
pub(super) mod beside_the_start;

#[cfg(all(test, target_os = "windows"))]
pub(super) mod owed_tests {
    use super::super::host_ledger::{self, FwdTarget};
    use super::*;
    use crate::start::stand_ins::{each_runs, held_for, none_starts};
    use crate::start::{STAND_IN, WAITS};
    use std::time::{Duration, Instant};

    const A: &str = "{4D36E972-E325-11CE-BFC1-08002BE10318}";
    const B: &str = "{4D36E972-E325-11CE-BFC1-08002BE10319}";

    /// The routers' statics, by one test at a time, and empty.
    pub(in crate::overlay) fn alone() -> std::sync::MutexGuard<'static, ()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        // The thread of the test before may be on its way out.
        let from = Instant::now();
        while undoing().is_some() && from.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        *undoing() = None;
        owed_nat().clear();
        said_nat().clear();
        held_nat().clear();
        *FORWARDING.lock().unwrap_or_else(|e| e.into_inner()) = host_ledger::ForwardingHolds::new();
        host_ledger::forget_routers(&host_ledger::recorded_nat(), Vec::new());
        WAY.reset();
        STOP.reset();
        undo::bound_of_the_tests(None);
        one
    }

    fn recorded() -> (Vec<String>, Vec<String>) {
        (
            host_ledger::recorded_nat(),
            host_ledger::recorded_forwarding(),
        )
    }

    fn found(guid: &str, was_disabled: bool) -> FwdTarget {
        FwdTarget {
            identity: format!("guid:{guid}"),
            if_index: 7,
            was_disabled,
        }
    }

    /// A router of two blocks that turned forwarding on for the adapter [`A`]. Only
    /// inside a stand-in's scope: its end runs the system's programs.
    fn router() -> SubnetRouterGuard {
        let t = found(A, true);
        let mut holds = FORWARDING.lock().unwrap();
        holds.hold(&t);
        host_ledger::record_forwarding(holds.forwarding_guids());
        host_ledger::record_nat(&nat_names(2));
        held_nat().extend(nat_names(2));
        let mut router = SubnetRouterGuard::inert("roomler", &["a".into(), "b".into()]);
        router.forwarding.push(t);
        router.nat = nat_names(2);
        router.active = true;
        router
    }

    #[test]
    fn a_routers_end_that_was_not_started_stays_recorded_and_is_made_later() {
        let _alone = alone();
        let all = (nat_names(2), vec![A.to_string()]);
        let (none, asked) = none_starts();
        STAND_IN.sync_scope(none.clone(), || {
            let _router = router();
            assert_eq!(recorded(), all);
        });
        assert_eq!(asked.lock().unwrap().len(), 2, "{asked:?}");
        assert_eq!(recorded(), all, "nothing of it has happened");

        let here = |_: &str| Some(7);
        STAND_IN.sync_scope(none, || undo_what_is_owed(here));
        assert_eq!(recorded(), all, "nor now");
        let (runs, asked) = each_runs();
        {
            let _setup = SETUPS.try_read().expect("no undoing is at work");
            STAND_IN.sync_scope(runs.clone(), || undo_what_is_owed(here));
            assert!(asked.lock().unwrap().is_empty(), "not beside a setup");
        }
        STAND_IN.sync_scope(runs, || undo_what_is_owed(here));
        assert_eq!(recorded(), (vec![], vec![]));
        let asked = asked.lock().unwrap().join("\n");
        for name in nat_names(2) {
            assert!(asked.contains(&format!("'{name}'")), "{asked}");
        }
        assert!(asked.contains("$ifs = @(7);"), "{asked}");
        assert_eq!(
            asked.lines().count(),
            1,
            "one program undoes it all: {asked}"
        );
    }

    /// The next router of this process finds the adapter forwarding: that is our
    /// doing, and its own end switches it off.
    #[test]
    fn a_later_router_takes_over_what_an_earlier_one_left() {
        let _alone = alone();
        let (none, _) = none_starts();
        STAND_IN.sync_scope(none, || drop(router()));
        let mut holds = FORWARDING.lock().unwrap();
        holds.hold(&found(A, false));
        assert_eq!(holds.forwarding_guids(), [A]);
        assert!(holds.release(&format!("guid:{A}")), "ours to switch off");
    }

    /// Every org's router has the same names. The first one's end leaves the
    /// instances to the second, and neither the end nor a later try takes them out
    /// under it. The last one's end does.
    #[test]
    fn an_instance_that_another_router_has_stays() {
        let _alone = alone();
        let (runs, asked) = each_runs();
        STAND_IN.sync_scope(runs.clone(), || {
            let second = router();
            drop(router());
            assert!(asked.lock().unwrap().is_empty(), "{asked:?}");
            assert_eq!(recorded().0, nat_names(2));
            // Owed by an end whose program did not start while this one was set up.
            owed_nat().extend(nat_names(1));
            undo_what_is_owed(|_| None);
            assert!(asked.lock().unwrap().is_empty(), "{asked:?}");
            drop(second);
        });
        assert!(
            asked
                .lock()
                .unwrap()
                .join("\n")
                .contains("'roomler-overlay'")
        );
        assert_eq!(recorded(), (vec![], vec![]));
        assert!(owed_nat().is_empty() && held_nat().is_empty());
    }

    /// An instance that WinNAT refused a router is not that router's.
    #[test]
    fn a_router_lets_go_of_what_was_refused() {
        let _alone = alone();
        let (cidrs, names) = (["a", "b"].map(String::from), nat_names(2));
        held_nat().extend(names.clone());
        held_nat().extend(names.clone());
        let mut held = names.clone();
        let refused = [("a".to_string(), "it overlaps".to_string())];
        let_go_of_refused(&mut held, &cidrs, &names, &refused);
        assert_eq!(held, names[1..]);
        let left = |name: &String| held_nat().iter().filter(|n| *n == name).count();
        assert_eq!((left(&names[0]), left(&names[1])), (1, 2));
    }

    /// A router that is refused again and again says once that its instances are still
    /// to be taken out, and once more when that was over in between.
    #[test]
    fn what_a_router_leaves_is_said_once_until_it_is_over() {
        let _alone = alone();
        let (lines, _log) = super::super::said::Lines::start();
        let said = || lines.with("are still to be taken out").len();
        let refused = || STAND_IN.sync_scope(none_starts().0, || drop(router()));
        refused();
        refused();
        assert_eq!(said(), 1, "it is not over");
        STAND_IN.sync_scope(each_runs().0, || undo_what_is_owed(|_| Some(7)));
        refused();
        assert_eq!(said(), 2, "it was over");
        nat_is_settled(&nat_names(2));
        refused();
        assert_eq!(said(), 3, "a router had them");
    }

    /// The thread itself: a router's end whose program is in use is made as soon as
    /// that is free, and the thread ends with it.
    #[test]
    fn a_routers_end_is_made_by_a_thread() {
        let _alone = alone();
        let (held, asked) = held_for(5);
        WAITS.sync_scope(Duration::from_millis(1), || {
            STAND_IN.sync_scope(held, || drop(router()));
        });
        let from = Instant::now();
        while undoing().is_some() {
            assert!(from.elapsed() < Duration::from_secs(20), "{asked:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(recorded().0, Vec::<String>::new(), "{asked:?}");
        assert!(owed_nat().is_empty());
        // Two of its own, and the thread's until one ran.
        assert!(asked.lock().unwrap().len() >= 6, "{asked:?}");
    }

    /// What is newly owed does not wait for the end of a long ladder.
    #[test]
    fn what_is_newly_owed_is_tried_soon() {
        let _alone = alone();
        let (none, asked) = none_starts();
        let waited = std::cell::RefCell::new(Vec::new());
        owed_nat().extend(nat_names(1));
        *undoing() = Some(false);
        let waits = |w: Duration| {
            let mut waited = waited.borrow_mut();
            waited.push(w.as_secs());
            // The third wait is long, and in its midst another router ends. The
            // program is free again then.
            match waited.len() {
                4 => *undoing() = Some(true),
                5 => owed_nat().clear(),
                _ => {}
            }
        };
        STAND_IN.sync_scope(none, || undo_until_none_is_owed(|_| None, waits, false));
        // 5 s, 10 s, the first 5 s of 20 s, and then the first wait again.
        assert_eq!(*waited.borrow(), [5; 5]);
        assert_eq!(asked.lock().unwrap().len(), 2, "{asked:?}");
        assert!(undoing().is_none(), "it says that it has ended");
    }

    use super::beside_the_start::{Windows, left_by_a_router, start_beside, until};

    /// As a start owes it, with no thread that undoes it.
    fn an_earlier_run_left_its_instance() {
        let left = left_by_a_router();
        let (nat, _) = owe_an_earlier_runs(&left.nat, &left.forwarding);
        assert_eq!(nat, left.nat);
        host_ledger::record_nat(&nat);
        assert!(WAY.is_an_earlier_runs());
    }

    /// #5310 — Windows does not answer. Each try is ended at its bound and the next one
    /// comes later. The ledger keeps the instance, the way stays blocked, and the log
    /// says each time what a person can do. At last Windows answers.
    #[test]
    fn a_removal_that_never_ends_is_ended_and_tried_again() {
        let _alone = alone();
        undo::bound_of_the_tests(Some(Duration::from_millis(150)));
        let windows = Windows::default();
        let (lines, _log) = super::super::said::Lines::start();
        an_earlier_run_left_its_instance();
        *undoing() = Some(false);
        let waited = std::cell::RefCell::new(Vec::new());
        let waits = |w: Duration| {
            waited.borrow_mut().push(w.as_secs());
            let tries = windows.asked_for("Remove-NetNat");
            assert_eq!(lines.with("is NOT undone").len(), tries);
            assert!(WAY.is_blocked() && WAY.is_an_earlier_runs());
            assert_eq!(recorded().0, nat_names(1), "a crash now loses it");
            // The last piece of the third wait.
            if waited.borrow().len() == 7 {
                windows.answers_with(0);
            }
        };
        STAND_IN.sync_scope(windows.stand_in(), || {
            undo_until_none_is_owed(|_| None, waits, true);
        });
        assert_eq!(*waited.borrow(), [5; 7], "5 s, then 10 s, then 20 s");
        assert_eq!(windows.asked_for("Remove-NetNat"), 4, "the first at once");
        let said = &lines.with("is NOT undone")[0];
        assert_eq!(said.level, tracing::Level::WARN);
        let by_hand = "Remove-NetNat -Name roomler-overlay -Confirm:$false";
        for words in [by_hand, "offers no route", "restart Windows"] {
            assert!(said.text.contains(words), "{}", said.text);
        }
        assert!(recorded().0.is_empty() && !WAY.is_blocked());
        assert!(undoing().is_none(), "it says that it has ended");
    }

    /// #5310 — meanwhile the node offers nothing and says why, and neither its first
    /// setup nor a retry begins. What such a setup leaves takes nothing out either.
    #[tokio::test(start_paused = true)]
    #[allow(clippy::await_holding_lock)] // the routers' statics, for this test alone
    async fn no_router_is_set_up_beside_a_removal_that_did_not_answer() {
        let _alone = alone();
        undo::bound_of_the_tests(Some(Duration::from_millis(50)));
        let windows = Windows::default();
        an_earlier_run_left_its_instance();
        let routes = vec!["10.9.0.0/24".to_string()];
        let blocks = ["100.64.0.0/22".to_string()];
        let node = async {
            let offer = gate_offer(routes.clone(), false).await;
            assert_eq!((offer.routes.len(), &offer.unasked), (0, &routes));
            let why = offer.withheld.expect("it says why");
            assert!(why.contains("WinNAT") && !why.contains("Home"), "{why}");
            let (_, retried) = try_again("roomler", &blocks, &routes, false).await;
            let not_yet = Retried::Unproven(Unproven::EarlierRouter);
            assert_eq!(format!("{retried:?}"), format!("{not_yet:?}"));
            assert!(windows.asked().is_empty(), "nothing waits for Windows here");

            let (router, outcome) = enable("roomler", &blocks, &routes).await;
            assert_eq!(outcome.failed_step(), Some(SetupStep::EarlierRouter));
            assert_eq!(windows.asked_for("Remove-NetNat"), 1, "its own try");
            assert_eq!(windows.asked().len(), 1, "{:?}", windows.asked());
            drop(router);
            assert_eq!(windows.asked().len(), 1, "it made nothing");
        };
        STAND_IN.scope(windows.stand_in(), node).await;
        assert_eq!(recorded().0, nat_names(1));

        // No thread was to be had for it so far. The node's next look begins one.
        assert!(undoing().is_none());
        undo::bound_of_the_tests(None);
        windows.answers_with(0);
        let next = try_again("roomler", &blocks, &routes, false);
        let next = STAND_IN.scope(windows.stand_in(), next);
        let (_, retried) = crate::start::WAITS
            .scope(Duration::from_millis(1), next)
            .await;
        assert!(matches!(
            retried,
            Retried::Unproven(Unproven::EarlierRouter)
        ));
        until("nobody tries it again", || recorded().0.is_empty());
        until("its thread goes on", || undoing().is_none());
        assert!(!WAY.is_blocked());
    }

    /// #5310 — an adapter that went away while a try of its own did not answer took its
    /// forwarding along. Nothing is left to undo, and nothing blocks the next router.
    #[test]
    fn an_adapter_that_is_gone_blocks_nothing() {
        let _alone = alone();
        undo::bound_of_the_tests(Some(Duration::from_millis(50)));
        let windows = Windows::default();
        FORWARDING.lock().unwrap().owe(&[format!("guid:{A}")]);
        *undoing() = Some(false);
        let looks = std::cell::Cell::new(0);
        // There for the look that begins the try, and gone behind it.
        let there = |_: &str| {
            looks.set(looks.get() + 1);
            windows.asked().is_empty().then_some(7)
        };
        let waits = |_: Duration| panic!("it is not tried again");
        STAND_IN.sync_scope(windows.stands_still(), || {
            undo_until_none_is_owed(there, waits, true);
        });
        assert!(looks.get() > 1 && windows.asked().len() == 1);
        assert!(undoing().is_none() && !WAY.is_blocked());
        let kept = FORWARDING.lock().unwrap().forwarding_guids();
        assert_eq!(kept, [A], "for when it is back");
    }

    /// #5310 — Windows has answered, and it did not take the instance out. Nothing of
    /// ours can come late then, so the router is set up as before, with what is there:
    /// WinNAT keeps an instance for the same block. Its end takes that out.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the routers' statics, for this test alone
    async fn a_router_takes_over_what_windows_refused_to_take_out() {
        let _alone = alone();
        let windows = Windows::default();
        windows.answers_with(stop::AN_INSTANCE_STAYS);
        an_earlier_run_left_its_instance();
        let routes = vec!["10.9.0.0/24".to_string()];
        let blocks = ["100.64.0.0/22".to_string()];
        let node = async {
            assert_eq!(undo_what_is_owed(|_| None), Tried::Failed);
            assert!(!WAY.is_blocked());
            let (router, retried) = try_again("roomler", &blocks, &routes, false).await;
            let Retried::SetUp(outcome) = retried else {
                panic!("{retried:?}");
            };
            assert_eq!(outcome.v4, Ok(()));
            assert_eq!(
                (held_nat().clone(), recorded().0),
                (nat_names(1), nat_names(1))
            );
            assert_eq!(
                undo_what_is_owed(|_| None),
                Tried::Done,
                "it is the router's"
            );
            assert_eq!(windows.asked_for("Remove-NetNat"), 2);
            windows.answers_with(0);
            drop(router);
        };
        STAND_IN.scope(windows.stand_in(), node).await;
        assert_eq!(windows.asked_for("Remove-NetNat"), 3);
        assert!(recorded().0.is_empty());
    }

    /// #5310 — a stop while that is at work ends it, and starts no other. The exit does
    /// not wait, and the ledger has it for the next start.
    #[test]
    fn a_stop_ends_the_removal_and_leaves_it_to_the_next_start() {
        let _alone = alone();
        let windows = Windows::default();
        let start = start_beside(&windows);
        start
            .recv_timeout(Duration::from_secs(5))
            .expect("it goes on");
        until("it did not begin", || {
            windows.asked_for("Remove-NetNat") == 1
        });
        // An exit that no stop came before leaves it alone as well.
        assert!(!wait_for_stop_revert());
        let from = Instant::now();
        note_stopping();
        assert!(!wait_for_stop_revert(), "it is not undone");
        assert!(
            from.elapsed() < Duration::from_secs(5),
            "{:?}",
            from.elapsed()
        );
        until("its thread goes on", || undoing().is_none());
        assert_eq!(windows.asked().len(), 1, "{:?}", windows.asked());
        assert_eq!(recorded().0, nat_names(1), "the next start's");
        STOP.reset();
    }

    /// #5310 — an interface that is on again right after we switched it off is somebody
    /// else's: it is not switched off again and again.
    #[test]
    fn an_interface_that_forwards_again_is_left_alone() {
        let _alone = alone();
        let windows = Windows::default();
        windows.answers_with(stop::FORWARDS_AGAIN);
        FORWARDING.lock().unwrap().owe(&[format!("guid:{A}")]);
        STAND_IN.sync_scope(windows.stand_in(), || {
            assert_eq!(undo_what_is_owed(|_| Some(7)), Tried::Done);
        });
        assert_eq!(windows.asked().len(), 1);
        assert_eq!(recorded(), (vec![], vec![]));
        assert!(owed_forwarding(|_| Some(7)).is_empty());
    }

    /// #5310 — forwarding owed beside a NAT that stays. A try that read both back has
    /// switched it off, so no later one does: another program may have turned it on since.
    /// The instance alone is tried again. Where Windows did not say what is left, nothing
    /// may have been switched off: it is owed for three tries in all, and with no instance
    /// there is nothing left to try behind them. One that was ended at its bound says
    /// nothing, and does not count: both are tried again.
    #[test]
    fn forwarding_owed_beside_a_nat_that_stays_is_switched_off_once() {
        let _alone = alone();
        // As a new start does.
        let owe = |names: &[String]| {
            host_ledger::forget_nat(&nat_names(1));
            *FORWARDING.lock().unwrap() = host_ledger::ForwardingHolds::new();
            let (nat, forwarding) = owe_an_earlier_runs(names, &[A.into()]);
            host_ledger::record_nat(&nat);
            host_ledger::record_forwarding(forwarding);
            assert_eq!(recorded(), (names.to_vec(), vec![A.to_string()]));
        };
        let tries = |windows: &Windows, n: usize| -> Vec<Tried> {
            let one = |_| undo_what_is_owed(|_| Some(7));
            STAND_IN.sync_scope(windows.stand_in(), || (0..n).map(one).collect())
        };
        let (lines, _log) = super::super::said::Lines::start();
        let switched_off = |windows: &Windows| -> Vec<bool> {
            let asked = windows.asked();
            asked.iter().map(|a| a.contains("$ifs = @(7);")).collect()
        };
        let gave_up = || lines.with("did not say whether it is off").len();

        let windows = Windows::default();
        windows.answers_with(stop::AN_INSTANCE_STAYS);
        owe(&nat_names(1));
        assert_eq!(tries(&windows, 4), [Tried::Failed; 4]);
        assert_eq!(windows.asked_for("$nat = @('roomler-overlay')"), 4);
        assert_eq!(switched_off(&windows), [true, false, false, false]);
        assert_eq!(recorded(), (nat_names(1), vec![]));
        assert_eq!(lines.with("was switched off once").len(), 1);
        assert_eq!(lines.with("is NOT undone").len(), 4);
        assert!(!WAY.is_blocked());

        let windows = Windows::default();
        windows.answers_with(1);
        owe(&nat_names(1));
        assert_eq!(tries(&windows, 2), [Tried::Failed; 2]);
        assert_eq!(recorded(), (nat_names(1), vec![A.to_string()]), "owed");
        // Another caller owes it as well. That is no new debt.
        FORWARDING.lock().unwrap().owe(&[format!("guid:{A}")]);
        assert_eq!(gave_up(), 0);
        assert_eq!(tries(&windows, 2), [Tried::Failed; 2]);
        assert_eq!(windows.asked_for("$nat = @('roomler-overlay')"), 4);
        assert_eq!(switched_off(&windows), [true, true, true, false]);
        assert_eq!(recorded(), (nat_names(1), vec![]));
        assert_eq!(gave_up(), 1);
        assert_eq!(lines.with("was switched off once").len(), 1, "nobody knows");
        assert_eq!(lines.with("may not be undone").len(), 4);
        assert!(!WAY.is_blocked());

        let windows = Windows::default();
        windows.answers_with(1);
        owe(&[]);
        let (failed, done) = (Tried::Failed, Tried::Done);
        assert_eq!(tries(&windows, 4), [failed, failed, done, done]);
        assert_eq!(switched_off(&windows), [true; 3], "nothing left to try");
        assert_eq!(recorded(), (vec![], vec![]));
        assert_eq!(gave_up(), 2);

        undo::bound_of_the_tests(Some(Duration::from_millis(50)));
        let windows = Windows::default();
        owe(&nat_names(1));
        assert_eq!(tries(&windows, 4), [Tried::Failed; 4]);
        until("a try did not begin", || windows.asked().len() == 4);
        assert_eq!(switched_off(&windows), [true; 4], "is it off?");
        assert_eq!(recorded(), (nat_names(1), vec![A.to_string()]));
    }

    #[test]
    fn a_routers_end_that_ran_leaves_nothing_recorded() {
        let _alone = alone();
        let (runs, _) = each_runs();
        STAND_IN.sync_scope(runs, || drop(router()));
        assert_eq!(recorded(), (vec![], vec![]));
        assert!(owed_nat().is_empty());
    }

    #[test]
    fn a_purge_that_was_not_started_leaves_the_router_to_the_ledger() {
        let _alone = alone();
        let both = [A, B].map(String::from);
        let here = |g: &str| (g == A).then_some(7);
        let (none, _) = none_starts();
        STAND_IN.sync_scope(none, || {
            assert_eq!(remove_nat_instances(&nat_names(1)), nat_names(1));
            assert_eq!(restore_forwarding_by(&both, here), both);
        });
        // And it is there for the next router's record.
        let holds = || FORWARDING.lock().unwrap().forwarding_guids();
        assert_eq!((owed_nat().clone(), holds()), (nat_names(1), both.to_vec()));
        let (runs, _) = each_runs();
        STAND_IN.sync_scope(runs, || {
            assert!(remove_nat_instances(&nat_names(1)).is_empty());
            assert_eq!(restore_forwarding_by(&both, here), [B], "it is away");
        });
        assert_eq!(holds(), [B]);
    }

    /// The purge of a start does not find the adapter, which comes back with this
    /// run. Switched off as it came up, it is nobody's debt any more: a setup has
    /// nothing to undo first.
    #[test]
    fn an_adapter_that_was_owed_and_is_switched_off_costs_the_setup_nothing() {
        let _alone = alone();
        let (runs, asked) = each_runs();
        STAND_IN.sync_scope(runs, || {
            assert_eq!(restore_forwarding_by(&[A.into()], |_| None), [A]);
            assert!(asked.lock().unwrap().is_empty(), "it is not there");
            assert!(adapter_came_up_forwarding(7, A));
        });
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(owed_forwarding(|_| Some(7)).is_empty(), "nothing to undo");
        assert!(recorded().1.is_empty());
    }

    #[test]
    fn an_adapter_that_came_up_forwarding_is_switched_off_later() {
        let _alone = alone();
        let (none, _) = none_starts();
        let off = STAND_IN.sync_scope(none, || adapter_came_up_forwarding(7, A));
        assert!(!off);
        assert_eq!(recorded().1, [A], "the next start knows of it");
        let (runs, asked) = each_runs();
        STAND_IN.sync_scope(runs.clone(), || undo_what_is_owed(|_| Some(7)));
        assert!(recorded().1.is_empty());
        assert!(STAND_IN.sync_scope(runs, || adapter_came_up_forwarding(7, A)));
        assert_eq!(asked.lock().unwrap().len(), 2);
        assert!(recorded().1.is_empty());
    }
}

#[cfg(test)]
mod offer_tests {
    use super::{
        NETSTACK_FORWARDS_NOTHING, OfferTracker, Retried, RouteOffer, SetupFailure, SetupOutcome,
        SetupStep, Unproven, forward_policy_accepts, gate_offer_with, has_v6_uplink,
        linux_v4_outcome, linux_v6_outcome, nat_retry_delay, netstack_offer, offer_after_setup,
        sysctl_flag, windows_forwarding_dead, windows_outcome, winnat_uncovered,
    };
    use std::time::{Duration, Instant};

    /// FR-97 P0c-3 — a netstack node offers nothing it was configured to, and
    /// says why, before any probe; with nothing to offer it says nothing.
    #[test]
    fn a_netstack_node_offers_nothing_and_says_why() {
        assert_eq!(
            netstack_offer(&routes(&["0.0.0.0/0", "10.1.0.0/24"]), true),
            Some(RouteOffer {
                withheld: Some(NETSTACK_FORWARDS_NOTHING.to_string()),
                ..Default::default()
            })
        );
        assert_eq!(netstack_offer(&[], true), None);
        assert_eq!(netstack_offer(&routes(&["0.0.0.0/0"]), false), None);
    }

    fn routes(r: &[&str]) -> Vec<String> {
        r.iter().map(|s| s.to_string()).collect()
    }

    /// A probe that must never run: polling it fails the test.
    async fn never() -> Result<(), Unproven> {
        panic!("probed a node that offers nothing, or with the probe switched off")
    }

    #[tokio::test]
    async fn a_host_that_can_serve_offers_everything_it_advertised() {
        let offer = gate_offer_with(routes(&["10.1.0.0/24", "0.0.0.0/0"]), false, async {
            Ok(())
        })
        .await;
        assert_eq!(
            offer,
            RouteOffer {
                routes: routes(&["10.1.0.0/24", "0.0.0.0/0"]),
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn a_host_that_cannot_serve_offers_nothing_and_says_why() {
        let offer = gate_offer_with(routes(&["0.0.0.0/0"]), false, async {
            Err(Unproven::CannotServe("Invalid class".to_string()))
        })
        .await;
        assert!(offer.routes.is_empty(), "nothing it cannot serve");
        assert_eq!(offer.withheld.as_deref(), Some("Invalid class"));
        assert!(offer.unasked.is_empty(), "it was asked");
    }

    /// A host that was not asked offers nothing and says that it is asked again, never
    /// that it cannot. It is asked soon and then less often. The setup and the offer
    /// follow its yes, a no is as a start's, and a retry that did not finish sets
    /// nothing up that was not asked for.
    #[tokio::test]
    async fn a_host_that_was_not_asked_is_asked_again() {
        let configured = routes(&["10.1.0.0/24", "0.0.0.0/0"]);
        let not_asked = async { Err(Unproven::NotAsked) };
        let offer = gate_offer_with(configured.clone(), false, not_asked).await;
        assert!(offer.routes.is_empty(), "nothing that was not asked for");
        let said = offer.withheld.clone().expect("it says why");
        assert!(said.contains("in use") && said.contains("again"), "{said}");
        assert!(!said.contains("Home") && !said.contains("WinNAT"), "{said}");
        assert!(said.chars().count() <= super::REASON_MAX, "{said}");

        let at = |s: u64| Duration::from_secs(s);
        let t0 = Instant::now();
        let mut t = OfferTracker::new(offer.clone(), true, false);
        assert!(!t.on_setup(&served(false), t0, 0.5), "no setup ran");
        assert_eq!((t.serve_routes(), t.exit_serves_v6()), (&[][..], None));
        assert!(t.tries_again() && t.retry_due(t0) && !t.withdrawn());
        assert_eq!(t.to_try(), (configured.clone(), false));
        for (now, next) in [(0, 5), (5, 15), (15, 35)] {
            let retried = t.unfinished("the task ended".into());
            assert!(!t.on_retry(retried, t0 + at(now), 0.5), "nothing new");
            assert!(!t.retry_due(t0 + at(next) - at(1)) && t.retry_due(t0 + at(next)));
        }
        assert_eq!(t.offer(), &offer);

        let mut no = t.clone();
        let why = "WinNAT is not available".to_string();
        let retried = Retried::Unproven(Unproven::CannotServe(why.clone()));
        assert!(no.on_retry(retried, t0, 0.5), "the server is told");
        assert_eq!(no.offer().withheld.as_ref(), Some(&why));
        assert!(no.offer().routes.is_empty() && !no.tries_again());

        let mut failed = t.clone();
        assert!(failed.on_retry(Retried::SetUp(nat_failure("no")), t0, 0.5));
        assert!(failed.offer().routes.is_empty() && failed.withdrawn());
        assert_eq!(failed.to_try(), (configured.clone(), true));

        assert!(t.on_retry(Retried::SetUp(served(false)), t0, 0.5));
        assert_eq!(t.offer().routes, configured);
        assert_eq!(t.offer().withheld, None);
        assert_eq!(t.exit_serves_v6(), Some(false), "as a start's");
        assert!(!t.tries_again());
    }

    /// #5310 — what an earlier router left is still to be undone: nothing is offered, not
    /// by force either, and the node says so. The retry is due as soon as that is done,
    /// however far its ladder was.
    #[test]
    fn an_offer_behind_an_earlier_router_is_tried_as_soon_as_that_is_undone() {
        let configured = routes(&["0.0.0.0/0", "10.1.0.0/24"]);
        let (t0, hour) = (Instant::now(), Duration::from_secs(3600));
        for force in [false, true] {
            let offer = RouteOffer::not_yet(configured.clone(), &Unproven::EarlierRouter);
            let why = offer.withheld.clone().expect("it says why");
            assert!(why.chars().count() <= super::REASON_MAX, "{why}");
            let mut t = OfferTracker::new(offer.clone(), true, force);
            assert!(t.offer().routes.is_empty() && t.serve_routes().is_empty());
            assert!(t.retry_due(t0) && t.is_behind_an_undo());
            for _ in 0..3 {
                let retried = Retried::Unproven(Unproven::EarlierRouter);
                assert!(!t.on_retry(retried, t0, 0.5), "nothing new");
            }
            assert_eq!(t.offer(), &offer);
            assert!(!t.retry_due(t0 + Duration::from_secs(1)));
            t.way_cleared(t0);
            assert!(t.retry_due(t0) && !t.is_behind_an_undo());
            assert_eq!(t.to_try(), (configured.clone(), false));

            // The host is in use in the same moment: the reason follows.
            let mut in_use = t.clone();
            let retried = Retried::Unproven(Unproven::NotAsked);
            assert!(!in_use.on_retry(retried, t0, 0.5) && !in_use.is_behind_an_undo());
            assert!(in_use.offer().withheld.as_ref().unwrap().contains("in use"));

            // Another router's end came between, and the setup did not begin.
            let not_begun = || SetupOutcome {
                v4: Err(SetupFailure {
                    step: SetupStep::EarlierRouter,
                    detail: String::new(),
                }),
                v6: false,
            };
            for _ in 0..9 {
                t.on_retry(Retried::SetUp(not_begun()), t0, 0.5);
            }
            assert!(t.withdrawn() && t.is_behind_an_undo() && t.offer().routes.is_empty());
            assert_eq!(t.offer().withheld.as_ref(), Some(&why));
            assert!(!t.retry_due(t0 + Duration::from_secs(60)));
            t.way_cleared(t0 + hour);
            assert!(t.retry_due(t0 + hour) && !t.is_behind_an_undo());
            assert!(t.on_retry(Retried::SetUp(served(false)), t0 + hour, 0.5));
            assert_eq!((&t.offer().routes, t.tries_again()), (&configured, false));
        }
    }

    /// The program that asks the host is in use. That is not the host's answer.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn a_probe_whose_program_is_in_use_was_not_asked() {
        use crate::start::{STAND_IN, stand_ins};
        for (stand_in, says) in [
            (stand_ins::none_starts().0, Err(Unproven::NotAsked)),
            (stand_ins::each_runs().0, Ok(())),
        ] {
            assert_eq!(STAND_IN.scope(stand_in, super::probe()).await, says);
        }
        let (stand_in, _) = stand_ins::none_is_there();
        let no = STAND_IN.scope(stand_in, super::probe()).await;
        assert!(matches!(no, Err(Unproven::CannotServe(_))), "{no:?}");
    }

    #[tokio::test]
    async fn nothing_to_offer_or_the_probe_switched_off_never_probes() {
        assert_eq!(
            gate_offer_with(Vec::new(), false, never()).await,
            RouteOffer::default()
        );
        assert_eq!(
            gate_offer_with(routes(&["0.0.0.0/0"]), true, never()).await,
            RouteOffer {
                routes: routes(&["0.0.0.0/0"]),
                ..Default::default()
            },
            "ROOMLERD_ROUTE_OFFER_UNPROBED=1 offers as before"
        );
    }

    /// The platform without a NAT arm says so, rather than offering a route
    /// nothing on the host would forward.
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    #[tokio::test]
    async fn a_platform_without_a_nat_arm_withholds() {
        assert!(super::probe().await.is_err());
    }

    fn nat_failure(detail: &str) -> SetupOutcome {
        SetupOutcome {
            v4: Err(SetupFailure {
                step: SetupStep::Nat,
                detail: detail.to_string(),
            }),
            v6: false,
        }
    }

    fn served(v6: bool) -> SetupOutcome {
        SetupOutcome { v4: Ok(()), v6 }
    }

    /// #3562 AC U1 — the probe is not the outcome. A setup that failed
    /// withdraws everything the probe offered, with the setup's own error as
    /// the reason, and schedules a retry; the same failure again changes
    /// nothing the server holds (no re-join); a later success restores the
    /// configured offer and stops retrying.
    #[test]
    fn a_failed_setup_withdraws_the_offer_and_a_later_success_restores_it() {
        let configured = routes(&["0.0.0.0/0", "192.168.7.0/24"]);
        let t0 = Instant::now();
        let mut t = OfferTracker::new(
            RouteOffer {
                routes: configured.clone(),
                ..Default::default()
            },
            true,
            false,
        );
        assert_eq!(
            t.exit_serves_v6(),
            Some(false),
            "an exit that has not set up yet states no IPv6, never nothing"
        );
        assert!(!t.withdrawn());

        let detail = "New-NetNat roomler-overlay: The object already exists.";
        assert!(t.on_setup(&nat_failure(detail), t0, 0.5), "re-join");
        assert!(t.offer().routes.is_empty(), "nothing it cannot serve");
        let reason = t.offer().withheld.clone().expect("a withdrawal says why");
        assert!(reason.contains(detail), "the setup's own error: {reason}");
        assert_eq!(t.exit_serves_v6(), None, "a node that offers nothing");
        assert!(t.withdrawn());
        assert!(!t.retry_due(t0));
        assert!(t.retry_due(t0 + Duration::from_secs(30)));

        assert!(
            !t.on_setup(&nat_failure(detail), t0 + Duration::from_secs(30), 0.5),
            "the same failure again is not news to the server"
        );
        assert!(t.withdrawn());
        assert_eq!(t.offer().withheld.as_deref(), Some(reason.as_str()));

        let t2 = t0 + Duration::from_secs(120);
        assert!(t.on_setup(&served(false), t2, 0.5), "re-join: restored");
        assert_eq!(
            t.offer(),
            &RouteOffer {
                routes: configured,
                ..Default::default()
            }
        );
        assert_eq!(t.exit_serves_v6(), Some(false));
        assert!(!t.withdrawn());
        assert!(!t.retry_due(t2 + Duration::from_secs(24 * 3600)));
    }

    /// #3562 — a re-offer goes out only when the offer changes: the step that
    /// failed is part of it, the text of the error never is (a host where
    /// New-NetNat keeps failing must not re-join on every retry).
    #[test]
    fn a_failure_at_another_step_re_offers_once_and_the_reason_text_never_does() {
        let t0 = Instant::now();
        let mut t = OfferTracker::new(
            RouteOffer {
                routes: routes(&["0.0.0.0/0"]),
                ..Default::default()
            },
            true,
            false,
        );
        assert!(t.on_setup(&nat_failure("first text"), t0, 0.0));
        assert!(!t.on_setup(&nat_failure("another text"), t0, 0.0));
        let chain = SetupOutcome {
            v4: Err(SetupFailure {
                step: SetupStep::ForwardChain,
                detail: "iptables: No chain/target/match by that name.".into(),
            }),
            v6: false,
        };
        assert!(t.on_setup(&chain, t0, 0.0), "another step is news");
        assert!(
            t.offer()
                .withheld
                .as_deref()
                .is_some_and(|r| r.contains("No chain/target/match")),
            "{:?}",
            t.offer().withheld
        );
    }

    /// #3562 — a failed setup is tried again, backing off: 30 s doubling to a
    /// 30-minute cap, each delay jittered down by at most a fifth.
    #[test]
    fn setup_retries_back_off_with_jitter_and_never_pass_30_minutes() {
        let s = Duration::from_secs;
        assert_eq!(nat_retry_delay(0, 0.0), s(24));
        assert_eq!(nat_retry_delay(0, 1.0), s(30));
        assert_eq!(nat_retry_delay(1, 1.0), s(60));
        assert_eq!(nat_retry_delay(5, 1.0), s(16 * 60));
        assert_eq!(nat_retry_delay(6, 1.0), s(30 * 60));
        assert_eq!(nat_retry_delay(40, 1.0), s(30 * 60));
        assert_eq!(nat_retry_delay(40, 0.0), s(24 * 60));
        assert_eq!(nat_retry_delay(0, 7.0), s(30), "jitter is clamped");
        assert_eq!(nat_retry_delay(u32::MAX, 1.0), s(30 * 60));
    }

    /// #3562 — `ROOMLERD_ROUTE_OFFER_UNPROBED=1` offers as before: whatever
    /// setup did, the offer stays, nothing is withdrawn and nothing retried.
    #[test]
    fn a_forced_offer_keeps_its_routes_whatever_setup_did() {
        let configured = routes(&["0.0.0.0/0"]);
        let t0 = Instant::now();
        let mut t = OfferTracker::new(
            RouteOffer {
                routes: configured.clone(),
                ..Default::default()
            },
            true,
            true,
        );
        t.on_setup(&nat_failure("x"), t0, 0.5);
        assert_eq!(t.offer().routes, configured);
        assert_eq!(t.offer().withheld, None);
        assert!(!t.withdrawn());
        assert!(!t.retry_due(t0 + Duration::from_secs(24 * 3600)));
    }

    /// #3562 — a probe that withheld left nothing to set up: its reason stands
    /// and the node states nothing about IPv6.
    #[test]
    fn a_probe_that_withheld_has_nothing_to_set_up() {
        let probed = RouteOffer {
            withheld: Some("WinNAT is not available".into()),
            ..Default::default()
        };
        let mut t = OfferTracker::new(probed.clone(), true, false);
        assert_eq!(t.exit_serves_v6(), None);
        assert!(!t.on_setup(&served(false), Instant::now(), 0.5));
        assert_eq!(t.offer(), &probed);
        assert_eq!(t.exit_serves_v6(), None);
        assert!(!t.withdrawn());
    }

    /// #3562 — a Linux FORWARD rule that would not append kills the exit's
    /// IPv4 only where the chain's policy drops; ip_forward reading 0 always
    /// does. Steps are judged in the order setup runs them.
    #[test]
    fn linux_withdraws_for_a_forward_rule_only_on_a_drop_policy() {
        let step = |r: Result<(), SetupFailure>| r.err().map(|f| f.step);
        let x = || Err::<(), String>("x".into());
        assert_eq!(
            step(linux_v4_outcome(Some(true), Ok(()), x(), Some(false))),
            Some(SetupStep::ForwardChain)
        );
        assert_eq!(
            step(linux_v4_outcome(Some(true), Ok(()), x(), Some(true))),
            None
        );
        assert_eq!(step(linux_v4_outcome(Some(true), Ok(()), x(), None)), None);
        assert_eq!(
            step(linux_v4_outcome(Some(false), Ok(()), Ok(()), None)),
            Some(SetupStep::Forwarding)
        );
        assert_eq!(step(linux_v4_outcome(None, Ok(()), Ok(()), None)), None);
        assert_eq!(
            step(linux_v4_outcome(
                Some(true),
                Err("nat".into()),
                x(),
                Some(false)
            )),
            Some(SetupStep::Nat)
        );
    }

    #[test]
    fn linux_reads_forwarding_and_the_forward_policy() {
        assert_eq!(sysctl_flag("1\n"), Some(true));
        assert_eq!(sysctl_flag("0"), Some(false));
        assert_eq!(sysctl_flag(""), None);
        assert_eq!(
            forward_policy_accepts("-P FORWARD DROP\n-A FORWARD -j DOCKER-USER\n"),
            Some(false)
        );
        assert_eq!(forward_policy_accepts("-P FORWARD ACCEPT\n"), Some(true));
        assert_eq!(forward_policy_accepts(""), None);
    }

    /// The reason lands on the admin row and in `roomler status`: bounded on
    /// the device as the probe's is.
    #[test]
    fn a_setup_reason_is_bounded() {
        let f = SetupFailure {
            step: SetupStep::Nat,
            detail: "e".repeat(1000),
        };
        assert!(f.reason().chars().count() <= 200, "{}", f.reason());
    }

    /// #3562 AC U2 — an exit states IPv6 only from its own IPv6 NAT outcome.
    #[test]
    fn an_exit_whose_v6_nat_did_not_come_up_states_no_ipv6() {
        let configured = routes(&["0.0.0.0/0"]);
        let stated = |o: SetupOutcome, state: bool| {
            offer_after_setup(&configured, &o, state)
                .expect("something to serve")
                .exit_serves_v6
        };
        assert_eq!(stated(served(false), true), Some(false));
        assert_eq!(stated(served(true), true), Some(true));
        assert_eq!(
            stated(served(true), false),
            None,
            "ROOMLERD_EXIT_V6_STATEMENT=0"
        );
        assert!(offer_after_setup(&[], &served(true), true).is_none());
        assert!(
            !windows_outcome(Ok(()), Ok(())).v6,
            "WinNAT is IPv4-only: a Windows exit always says no"
        );
        assert!(!linux_v6_outcome(false, Some(true), true));
        assert!(!linux_v6_outcome(true, Some(false), true));
        assert!(!linux_v6_outcome(true, None, true));
        assert!(!linux_v6_outcome(true, Some(true), false));
        assert!(linux_v6_outcome(true, Some(true), true));
    }

    /// #3562 — ip6tables applies its rules on a host with no IPv6 uplink, so
    /// the rules alone would make "yes" a lie on exactly the v4-only exit the
    /// issue names. A v6 uplink is a usable `::/0` on a device that holds a
    /// global address.
    #[test]
    fn a_v4_only_linux_uplink_is_no_v6_uplink() {
        let lo_reject = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo\n";
        let eth0_default = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00450003     eth0\n";
        let global = "20010db8000000000000000000000002 02 40 00 80     eth0\n";
        let link_local = "fe800000000000000000000000000002 02 40 20 80     eth0\n";
        assert!(!has_v6_uplink(lo_reject, global, "roomler0"));
        assert!(has_v6_uplink(
            &format!("{lo_reject}{eth0_default}"),
            global,
            "roomler0"
        ));
        assert!(!has_v6_uplink(eth0_default, link_local, "roomler0"));
        assert!(!has_v6_uplink(eth0_default, global, "eth0"), "the overlay");
        assert!(!has_v6_uplink("", "", "roomler0"));
    }

    #[test]
    fn windows_judges_forwarding_before_its_nat() {
        let o = windows_outcome(Err("fwd".into()), Err("New-NetNat x: y".into()));
        assert_eq!(o.v4.map_err(|f| f.step), Err(SetupStep::Forwarding));
        let o = windows_outcome(Ok(()), Err("New-NetNat x: y".into()));
        let f = o.v4.expect_err("a refused NAT is a dead exit");
        assert_eq!(f.step, SetupStep::Nat);
        assert!(f.reason().contains("New-NetNat x: y"), "{}", f.reason());
        assert_eq!(windows_outcome(Ok(()), Ok(())).v4, Ok(()));
    }

    /// #3562 — a Windows forwarding script that exited non-zero kills the
    /// exit only when the overlay adapter, a default route's egress, or every
    /// route's egress does not forward. One subnet's egress refusing (a VPN
    /// miniport, say) degrades that route as before, and the exit keeps its
    /// offer.
    #[test]
    fn windows_withdraws_only_for_forwarding_that_kills_the_exit() {
        let routes = |rs: &[&str]| rs.iter().map(|r| r.to_string()).collect::<Vec<_>>();
        let report = "OVERLAY 7\nROUTE 0.0.0.0/0 3\nROUTE 10.9.0.0/16 12\n\
                      AFTER 7 Enabled\nAFTER 3 Enabled\nAFTER 12 Disabled\n";
        let exit = routes(&["0.0.0.0/0", "10.9.0.0/16"]);
        assert_eq!(
            windows_forwarding_dead(report, &exit),
            None,
            "one subnet's egress"
        );

        let no_overlay = report.replace("AFTER 7 Enabled", "AFTER 7 Disabled");
        assert_eq!(
            windows_forwarding_dead(&no_overlay, &exit).as_deref(),
            Some("forwarding is off on the overlay adapter")
        );
        assert_eq!(
            windows_forwarding_dead("ROUTE 0.0.0.0/0 3\nAFTER 3 Enabled\n", &exit).as_deref(),
            Some("the overlay adapter was not found")
        );

        let dead_default = report
            .replace("AFTER 3 Enabled", "AFTER 3 Disabled")
            .replace("AFTER 12 Disabled", "AFTER 12 Enabled");
        assert_eq!(
            windows_forwarding_dead(&dead_default, &exit).as_deref(),
            Some("forwarding is off on the egress adapter of 0.0.0.0/0"),
            "a live subnet does not make a dead default an exit"
        );
        assert_eq!(
            windows_forwarding_dead("OVERLAY 7\nAFTER 7 Enabled\n", &routes(&["0.0.0.0/0"]))
                .as_deref(),
            Some("forwarding is off on the egress adapter of 0.0.0.0/0"),
            "an egress the script never found does not forward"
        );

        // A subnet router (no default route): dead only when no egress forwards.
        assert_eq!(
            windows_forwarding_dead(report, &routes(&["10.9.0.0/16"])).as_deref(),
            Some("forwarding is off on every advertised route's egress adapter")
        );
        assert_eq!(
            windows_forwarding_dead(&dead_default, &routes(&["10.9.0.0/16"])),
            None
        );
        // IPv6 routes are not WinNAT's: they never count as a default route.
        assert_eq!(
            windows_forwarding_dead(report, &routes(&["0.0.0.0/0", "::/0"])),
            None
        );
    }

    /// #3562 — a WinNAT refusal kills the exit only when no other ACTIVE
    /// instance's prefix contains the refused block: one that does translates
    /// it, and the exit keeps its offer. A prefix that only overlaps (the
    /// field cell: another instance inside the org's range) translates
    /// nothing. The first block left un-NATed names the failure.
    #[test]
    fn winnat_withdraws_only_for_a_block_nothing_translates() {
        let refused = |blocks: &[&str]| -> Vec<(String, String)> {
            blocks
                .iter()
                .map(|b| (b.to_string(), format!("New-NetNat {b}: overlaps")))
                .collect()
        };
        let covering = "roomler-old 100.64.0.0/10\n";
        assert_eq!(
            winnat_uncovered(refused(&["100.64.0.0/16"]), covering),
            Ok(())
        );
        assert_eq!(
            winnat_uncovered(refused(&["100.64.0.0/16"]), "other 100.64.200.0/24\n"),
            Err("New-NetNat 100.64.0.0/16: overlaps".to_string())
        );
        assert_eq!(
            winnat_uncovered(refused(&["100.64.0.0/16"]), ""),
            Err("New-NetNat 100.64.0.0/16: overlaps".to_string())
        );
        assert_eq!(
            winnat_uncovered(
                refused(&["100.64.0.0/16", "100.128.0.0/16", "100.129.0.0/16"]),
                covering
            ),
            Err("New-NetNat 100.128.0.0/16: overlaps".to_string()),
            "the first block nothing translates"
        );
        assert_eq!(
            winnat_uncovered(refused(&["100.64.0.0/16"]), "garbage\nname not-a-prefix\n"),
            Err("New-NetNat 100.64.0.0/16: overlaps".to_string()),
            "an unreadable line covers nothing"
        );
        assert_eq!(winnat_uncovered(Vec::new(), ""), Ok(()));
    }
}
