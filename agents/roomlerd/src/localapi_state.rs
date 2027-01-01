// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The agent daemon's [`LocalApiState`] — the live data the LocalAPI serves.
//!
//! Thin adapter (unification P1): turns the agent's enrolled identity + a
//! "connected" flag + the overlay runtime's published [`OverlayView`] into the
//! read-only `status` / `peers` / `flows` that the CLI (`roomler`) and the
//! desktop app read over the local pipe/socket (`tunnel_core::localapi::serve`).
//!
//! Wired in `run_cmd`: the connected flag and the overlay `watch` channel are
//! created there (stable across WS reconnects), the signaling loop updates them,
//! and the listener reads this state.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::watch;
use tunnel_core::localapi::{
    BrowsersAsk, ConnectionType, ConsentRequest, ControlDown, DaemonMode, ExternalPasswordState,
    FlowInfo, LocalApiState, NodeStatus, OverlayView, PeerInfo, RefusedBrowser, Request, Response,
    Secret, TrustedBrowser, TrustedBrowsersInfo,
};

use crate::config::PeerAuthPolicy;
use crate::consent_relay::RootReply;

/// How often the RTT prober ICMP-pings each carrier-reachable peer (P3b-3).
pub const RTT_PROBE_INTERVAL: Duration = Duration::from_secs(15);
/// A cached RTT older than this is dropped from the peer view (the peer stopped
/// answering) so the column fades to "—" rather than showing a stale number.
/// ~3 missed probes.
pub const RTT_STALE: Duration = Duration::from_secs(45);
/// Per-peer ICMP probe timeout — short so one unreachable peer can't stretch the
/// sequential cycle past [`RTT_PROBE_INTERVAL`].
const RTT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Shared RTT cache: overlay-ip → (last measured RTT ms, when measured). Written
/// by the prober task, read by [`DaemonState::peers`].
pub type RttCache = Arc<Mutex<HashMap<String, (u32, Instant)>>>;

/// The ICMP backend behind the `ping` verb, abstracted so [`DaemonState`]
/// never names the feature-gated `NetstackHandle` type: the netstack's
/// (`crate::overlay`, feature `overlay-netstack`) where the userspace stack
/// runs, and [`OsPinger`] on every other node.
#[async_trait]
pub trait NetstackPinger: Send + Sync {
    /// ICMP-ping `dst` (already resolved, either family) over the netstack;
    /// `Ok(rtt)` on reply.
    async fn ping(&self, dst: IpAddr, timeout: Duration) -> Result<Duration, String>;
}

/// P8-cosmetics — OS-level ICMP pinger for OS-TUN nodes, so the `peers` RTT
/// column is populated everywhere (it was netstack-only before — "— by-design
/// on OS-TUN"). Shells the platform `ping` once per probe and parses ping's
/// OWN reported round-trip (subprocess spawn cost never pollutes the number).
/// The overlay ICMP path is exactly what a user's own `ping 100.64.x.y`
/// exercises, so the column now shows the same truth they'd measure.
/// FR-134: Windows makes `ping.exe`'s own calls instead of starting it, because
/// a probe per peer every 15 s was a process a second. `ROOMLERD_PING_SUBPROCESS=1`
/// puts the subprocess back.
pub struct OsPinger;

#[async_trait]
impl NetstackPinger for OsPinger {
    async fn ping(&self, dst: IpAddr, timeout: Duration) -> Result<Duration, String> {
        #[cfg(windows)]
        if tunnel_core::env::node_env("PING_SUBPROCESS").as_deref() != Some("1") {
            return tokio::task::spawn_blocking(move || crate::icmp_win::echo(dst, timeout))
                .await
                .map_err(|e| e.to_string())?;
        }
        let target = dst.to_string();
        #[cfg(windows)]
        let ping = roomler_node_core::no_wait::windows_tool("ping.exe");
        #[cfg(not(windows))]
        let ping = "ping";
        let mut cmd = tokio::process::Command::new(ping);
        #[cfg(windows)]
        {
            let ms = timeout.as_millis().max(100).to_string();
            cmd.args(["-n", "1", "-w", &ms, &target]);
            // CREATE_NO_WINDOW — never flash a console under an interactive
            // session (the prober runs every 15 s).
            cmd.creation_flags(0x0800_0000);
        }
        #[cfg(target_os = "linux")]
        {
            let secs = timeout.as_secs().max(1).to_string();
            cmd.args(["-c", "1", "-W", &secs, &target]);
        }
        #[cfg(target_os = "macos")]
        {
            let ms = timeout.as_millis().max(1000).to_string();
            cmd.args(["-c", "1", "-W", &ms, &target]);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = crate::exec::start_kept(&mut cmd).map_err(|e| e.to_string())?;
        let answer = child.wait_with_output();
        let out = tokio::time::timeout(timeout + Duration::from_secs(2), answer)
            .await
            .map_err(|_| "ping subprocess timed out".to_string())?
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("no reply".into());
        }
        parse_ping_ms(&String::from_utf8_lossy(&out.stdout))
            .map(Duration::from_millis)
            .ok_or_else(|| "no rtt in ping output".into())
    }
}

/// Locale-tolerant extraction of the round-trip from `ping` output: the
/// integer immediately before the first standalone-ish "ms" ("time=4ms",
/// "Zeit=4ms", "time<1ms", "time=0.523 ms" ⇒ 4 / 4 / 1 / 0). Pure.
pub(crate) fn parse_ping_ms(s: &str) -> Option<u64> {
    for (idx, _) in s.match_indices("ms") {
        let head = s[..idx].trim_end();
        let num: String = head
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if num.is_empty() {
            continue; // "ms" inside a word ("streams") — keep scanning
        }
        if let Ok(v) = num.split('.').next().unwrap_or("").parse::<u64>() {
            return Some(v);
        }
    }
    None
}

/// FR-85 — the answer when this daemon has no recorder attached.
#[cfg(feature = "recording")]
fn recording_unavailable() -> Response {
    Response::Error {
        message: "screen recording is not available on this daemon".into(),
    }
}

/// Live daemon state behind the LocalAPI. Built once in `run_cmd`, wrapped in an
/// `Arc<dyn LocalApiState>` for the listener; reads are cheap clones off a
/// `watch` borrow + an atomic load.
pub struct DaemonState {
    node_id: String,
    /// Mutable so a LocalAPI rename is reflected in `status()` immediately
    /// (the server-side name still updates on the next reconnect's hello).
    name: Mutex<String>,
    version: String,
    mode: DaemonMode,
    /// Root or LocalSystem, read once at construction (a daemon never changes
    /// account). `status` reports it beside `mode`, which names the kind of
    /// node, not the account.
    privileged: bool,
    tenant_id: Option<String>,
    /// Set while the PRIMARY's signaling WS connection is live (updated by the
    /// signaling loop's per-connection guard). While it is false, `peers()`
    /// still lists what the primary's mesh holds, marked as last known (#4367):
    /// the overlay runtime outlives the socket and its carriers keep running,
    /// so only a runtime that ended (the `runtime_alive` probe) lists none.
    connected: Arc<AtomicBool>,
    /// The overlay runtime's latest view. An empty `Default` when overlay is
    /// disabled or this build lacks `overlay-l3` (nothing publishes) — so
    /// `peers()` is simply empty there.
    overlay: watch::Receiver<OverlayView>,
    /// #4367 — does a tenant's overlay runtime still run? `peers()` asks it for
    /// every org it lists (#4461), because a runtime's view keeps its last list
    /// after the runtime ends. The daemon's composition passes
    /// `overlay::runtime_alive` ([`Self::for_daemon`]); test states built with
    /// the test-only `DaemonState::new` answer yes.
    runtime_alive: RuntimeAlive,
    /// The SAME consent broker the signaling loop prompts on (injected from
    /// `run_cmd`) — so `consent_decide` gates on the LIVE pending set and reads
    /// the broker's own sentinel dir, rather than a throwaway broker over a
    /// re-resolved path.
    consent: crate::consent::ConsentBroker,
    /// FR-51 P4 — the primary enrollment is ephemeral (from the loaded
    /// config). Surfaces in `status()` so `roomler status` can say the device
    /// removes itself.
    ephemeral: bool,
    /// FR-43 P3a — this process is a one-row Mac's GUI worker: it holds no
    /// enrollment, and its hub and its `self_view` have only the stand-in
    /// control plane behind them ([`crate::unenrolled`]). The root half holds
    /// the machine's server and its host roles.
    no_enrollment: bool,
    /// #3864 — where such a worker asks the root half for the consent
    /// questions the root half asks, and sends their answers: the root
    /// daemon's person socket, with #4011's kept list ([`crate::consent_relay::Relay`]).
    root_half: crate::consent_relay::Relay,
    /// #3967 — this process runs as a person on a Mac: a per-user half,
    /// beside a root half when the Mac has two rows (or a one-row Mac's
    /// worker, with [`Self::no_enrollment`]). It lists the root half's
    /// questions to its person's app too, and, holding an enrollment, tells
    /// the root half so ([`crate::consent_relay::keep_telling`]). Read from the
    /// process, never in a test, which says it with
    /// [`Self::with_macs_per_user_half`].
    macs_per_user_half: bool,
    /// #3967 — on a Mac's root half, the announcements its person socket
    /// takes ([`crate::consent_relay::announcements`]), which its verdict
    /// reads at every prompt. `None` on every other daemon, which refuses
    /// one.
    announcements: Option<Arc<crate::consent_relay::Announcements>>,
    /// FR-27 — live remote-control sessions, written by every signalling
    /// loop through its `ViewerIndicator`. `None` in tests and in any daemon
    /// shape that never runs signalling.
    rc_sessions: Option<crate::rc_sessions::RcSessionRegistry>,
    /// FR-151 — the newest ask for an update this daemon recorded (an
    /// operator's push, or its person's own ask), which `live_work` answers
    /// as an age. The process's book ([`crate::updater::ask_book`]), which the
    /// trigger forwarder writes.
    asks: Arc<crate::updater::AskBook>,
    /// The ICMP backend for the `ping` verb. The daemon always passes one: the
    /// netstack's, else [`OsPinger`] (`app.rs:5090-5099`). `None` only in tests.
    pinger: Option<Arc<dyn NetstackPinger>>,
    /// The tunnel-client hub (P3b-2 PR-C) — the same instance the signaling loop
    /// publishes its egress into. Backs the `flows` / `create_forward` /
    /// `create_socks5` / `kill_flow` verbs; the daemon originates tunnels over
    /// its own agent WS.
    tunnel_hub: crate::tunnel::client_mgr::TunnelClientHub,
    /// Per-peer RTT cache filled by the ICMP prober task (P3b-3), read by
    /// `peers()` to populate `rtt_ms`. The daemon runs the prober on every
    /// node, with its one pinger; until a peer answers, `rtt_ms` is `None`.
    rtt_cache: RttCache,
    /// P6: the declared-route reconciler backing the `Route*` verbs.
    /// `None` in unit tests / states built without one — the verbs then
    /// report empty/unsupported via the trait defaults' semantics.
    routes: Option<crate::tunnel::route_reconciler::RouteReconciler>,
    /// The daemon's resolved config path + the daemon-wide write lock, backing
    /// the `SetDeviceName` verb. `None` in unit tests / states built without a
    /// persist target — the verb then reports unsupported.
    config_persist: Option<(std::path::PathBuf, crate::config::WriteLock)>,
    /// FR-155 P3b (D2) — the one-row lock each local change to the config
    /// takes before the write lock: waited for [`INTERACTIVE_WITHIN`], then the
    /// change is refused with nothing changed. Off unless the run's gate is
    /// attached ([`Self::with_write_gate`]).
    ///
    /// [`INTERACTIVE_WITHIN`]: crate::one_row::write::INTERACTIVE_WITHIN
    write_gate: crate::one_row::write::Gate,
    /// Multi-org P1: live per-enrollment rows surfaced as `NodeStatus.orgs`.
    /// `None` in unit tests / states built without one → the field is empty
    /// (old-daemon shape).
    orgs: Option<OrgStatusRegistry>,
    /// Multi-org — every SECONDARY org's live overlay view, by tenant (see
    /// [`OrgViewRegistry`]). `None`/empty ⇒ single-org: `peers` returns the
    /// primary's flat list exactly as before.
    org_views: Option<OrgViewRegistry>,
    /// The daemon's live gate-4 flags, so a `ConfigSet` here takes effect at
    /// the same moment a pushed change would (`docs/remote-config.md`).
    /// `None` in unit tests → the save still lands, only the live re-seed is
    /// skipped.
    remote_config: Option<crate::remote_config::RemoteConfigServices>,
    /// FR-85 — the recorder's supervisor behind the recording verbs. `None`
    /// in unit tests and daemon shapes built without one → the verbs answer
    /// "not available". (The console-user gate is the LocalAPI listener's,
    /// applied before any of them reaches this state.)
    #[cfg(feature = "recording")]
    recorder: Option<Arc<crate::recording::manager::RecordingManager>>,
    /// FR-84 D5b — the org device list + mesh proxy behind the `Devices` /
    /// `Mesh` verbs (per-org server + agent token, a short cache). `None` in
    /// unit tests / states built without one → the trait default
    /// (`Upstream { code: "unsupported" }`).
    self_view: Option<Arc<crate::self_view::SelfView>>,
    /// FR-84 D3 — the `RestartDaemon` verb's handle into `run_cmd`. `None` in
    /// unit tests and daemon shapes built without one → the verb answers
    /// "not available", which is also what an older daemon's clients expect.
    restart: Option<RestartHandle>,
    /// FR-84 D3 — when this daemon process started (unix ms), reported with
    /// its pid so a client can tell the relaunched daemon from the one that
    /// left even when Windows hands the new process the old PID.
    started_at_ms: u64,
    /// FR-92 — on a supervised Mac the GUI WORKER runs keep busy, not this
    /// root daemon, so the keep-busy verbs ask it over the delegation channel.
    /// `None` everywhere else, and in the worker itself: there this process's
    /// own engine is the one that runs.
    ///
    /// FR-43 P3c — and `Status` reports that worker from it
    /// ([`NodeStatus::gui_worker`]).
    keep_busy_worker: Option<crate::delegate::DelegateHost>,
}

/// FR-84 D3 — what the `RestartDaemon` verb needs from `run_cmd`: who
/// supervises this process, the internal-shutdown sender the auto-updater
/// already uses, when the process started, and where the last accepted
/// restart is recorded. `run_cmd` keeps a clone and reads
/// [`Self::accepted_exit_code`] back once the graceful shutdown is done.
///
/// The verb ARMS a restart (records it, answers `DaemonRestarting`); only
/// [`Self::commit`] — called by the LocalAPI connection loop once that
/// answer has been written — starts the shutdown, so a caller never loses its
/// connection before it knows the restart was accepted. A restart the daemon
/// decides itself (FR-96 P2b, [`Self::arm_from_within`]) has no answer to
/// write, and its caller commits at once.
#[derive(Clone)]
pub struct RestartHandle {
    inner: Arc<RestartInner>,
}

struct RestartInner {
    supervision: crate::supervision::Supervision,
    shutdown: watch::Sender<bool>,
    started: Instant,
    record_path: std::path::PathBuf,
    /// One decision at a time: two requests racing must not both pass the
    /// rate limit before either has recorded itself.
    decide: tokio::sync::Mutex<()>,
    /// The accepted restart's exit code — set once, when a restart is armed.
    accepted: std::sync::OnceLock<i32>,
    /// The shutdown has been started (idempotence for [`RestartHandle::commit`]).
    committed: AtomicBool,
}

/// If the connection loop never gets to [`RestartHandle::commit`] (its task
/// was torn down between the answer and the write), an accepted restart
/// still happens this long after it was armed. The answer is ~100 bytes into
/// a pipe buffer, so on the normal path the commit comes first by orders of
/// magnitude; this only makes "accepted ⇒ restarted" unconditional.
const RESTART_COMMIT_FALLBACK: Duration = Duration::from_secs(5);

impl RestartHandle {
    pub fn new(
        supervision: crate::supervision::Supervision,
        shutdown: watch::Sender<bool>,
        started: Instant,
        record_path: std::path::PathBuf,
    ) -> Self {
        Self {
            inner: Arc::new(RestartInner {
                supervision,
                shutdown,
                started,
                record_path,
                decide: tokio::sync::Mutex::new(()),
                accepted: std::sync::OnceLock::new(),
                committed: AtomicBool::new(false),
            }),
        }
    }

    /// The exit code of the restart this process accepted, if it accepted
    /// one. `run_cmd` leaves with it after the graceful shutdown.
    pub fn accepted_exit_code(&self) -> Option<i32> {
        self.inner.accepted.get().copied()
    }

    /// Start the graceful shutdown of an ACCEPTED restart. Idempotent, and a
    /// no-op when nothing was accepted.
    pub fn commit(&self) {
        if self.inner.accepted.get().is_none() || self.inner.committed.swap(true, Ordering::SeqCst)
        {
            return;
        }
        tracing::info!(
            supervisor = self.inner.supervision.wire(),
            "restart: committed — starting the graceful shutdown"
        );
        let _ = self.inner.shutdown.send(true);
    }

    /// #3750 — leave now, through the same graceful door, with `code`: an end
    /// this process decided itself, with nothing to refuse and nothing to
    /// record. A restart already accepted keeps its own code.
    pub fn leave_with(&self, code: i32) {
        let _ = self.inner.accepted.set(code);
        self.commit();
    }

    /// The daemon's shutdown signal, for work that must end with the daemon.
    pub fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.inner.shutdown.subscribe()
    }

    /// Who supervises this process (FR-84 D3), decided once at startup.
    pub fn supervision(&self) -> crate::supervision::Supervision {
        self.inner.supervision
    }

    /// FR-96 P2b — arm a restart this daemon decided on ITSELF: its binary
    /// was replaced, and nothing it serves would be cut. The same gates as
    /// the LocalAPI verb, in the same order, through the same shared
    /// functions: a supervisor that will relaunch it, the persisted record
    /// that makes a restart loop impossible, and systemd's own read-back of
    /// the unit's policy. Two inputs differ, on purpose. `local_restart_enabled`
    /// is the owner's switch for restarts LOCAL CLIENTS ask for, and nobody is
    /// asking here. A recording is the caller's to weigh (its idle gate, and
    /// its ceiling).
    ///
    /// On `Ok` the restart is armed and recorded; the caller then
    /// [`Self::commit`]s it — there is no answer to write first.
    pub async fn arm_from_within(
        &self,
        reason: &str,
    ) -> Result<crate::supervision::RestartPlan, String> {
        use crate::supervision as sup;
        let reason = sup::sanitize_reason(reason);
        let inner = &self.inner;
        let _one_at_a_time = inner.decide.lock().await;
        let record_path = inner.record_path.clone();
        let last = match tokio::task::spawn_blocking(move || sup::read_last_request(&record_path))
            .await
        {
            Ok(Ok(last)) => last,
            Ok(Err(e)) => {
                return Err(format!(
                    "could not read the last restart's record ({e}) — that record is what keeps \
                     a restart loop impossible"
                ));
            }
            Err(e) => return Err(format!("restart record task: {e}")),
        };
        let now_ms = unix_now_ms();
        let plan = sup::decide_restart(&sup::RestartInputs {
            supervision: inner.supervision,
            enabled: true,
            last_request_ms: last,
            now_ms,
            uptime: inner.started.elapsed(),
            recording: false,
            already_accepted: inner.accepted.get().is_some(),
        })?;
        if let sup::Supervision::Systemd(unit) = inner.supervision {
            sup::confirm_systemd(unit, plan.exit_code).await?;
        }
        let record = sup::RestartRecord {
            at_ms: now_ms,
            pid: std::process::id(),
            supervisor: plan.supervisor.to_string(),
            reason: reason.clone(),
        };
        let record_path = inner.record_path.clone();
        match tokio::task::spawn_blocking(move || sup::write_record(&record_path, &record)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(format!(
                    "could not record this restart ({e}) — that record is what keeps a restart \
                     loop impossible"
                ));
            }
            Err(e) => return Err(format!("restart record task: {e}")),
        }
        let _ = inner.accepted.set(plan.exit_code);
        tracing::info!(
            %reason,
            supervisor = plan.supervisor,
            exit_code = plan.exit_code,
            "restart decided by this daemon: armed"
        );
        Ok(plan)
    }

    /// #3164 — macOS asked this process to quit with a Quit AppleEvent: System
    /// Settings' "Quit & Reopen" after a Screen Recording grant, or a script
    /// (`crate::macos_quit` has the table, and why Activity Monitor's Quit is
    /// not here). Under a supervisor that relaunches it, that is a restart:
    /// armed here with that supervisor's code and recorded as the verb records
    /// one; the caller then [`Self::commit`]s it, so it leaves through the same
    /// graceful door (no crash counted, no ephemeral unenroll).
    ///
    /// Not the verb's gates. The process quits either way (AppKit exits 0 when
    /// this returns `None`), so the only choice here is whether the device comes
    /// back. `local_restart_enabled` is the owner's switch for restarts LOCAL
    /// CLIENTS ask for, and the 30 s window bounds a client's re-sends; a quit
    /// is neither, and refusing it would be the offline device #3164 is about.
    /// Only something outside the daemon sends a quit, and launchd's own
    /// `ThrottleInterval` (10 s) spaces any relaunches it causes.
    ///
    /// Synchronous: AppKit calls it on the main thread. `None` when nothing
    /// relaunches this process ([`Supervision::None`]): there a quit is a stop.
    ///
    /// [`Supervision::None`]: crate::supervision::Supervision::None
    pub fn arm_for_quit(&self, reason: &str) -> Option<i32> {
        use crate::supervision as sup;
        let inner = &self.inner;
        if !inner.supervision.is_supervised() {
            return None;
        }
        // A restart already accepted (the verb's, or an earlier quit's) keeps
        // its code; the commit after this is idempotent.
        let exit_code = *inner
            .accepted
            .get_or_init(|| inner.supervision.restart_exit_code());
        let reason = sup::sanitize_reason(reason);
        let record = sup::RestartRecord {
            at_ms: unix_now_ms(),
            pid: std::process::id(),
            supervisor: inner.supervision.wire().to_string(),
            reason: reason.clone(),
        };
        // Recorded for "why did it restart" and the verb's window; a failure
        // costs only that, never the restart.
        if let Err(e) = sup::write_record(&inner.record_path, &record) {
            tracing::warn!(error = %e, "restart for a quit: not recorded; restarting anyway");
        }
        tracing::info!(
            %reason,
            supervisor = inner.supervision.wire(),
            exit_code,
            "restart armed for a Quit AppleEvent (#3164)"
        );
        Some(exit_code)
    }
}

/// #3164 — the two macOS grants as this process holds them
/// ([`NodeStatus::macos_grants`]). `None` off macOS, and in a process with no
/// GUI session (a Mac's root half), where neither grant could do anything.
/// Three cheap TCC/WindowServer reads, made only when a client asks.
fn macos_grants_now() -> Option<tunnel_core::localapi::MacosGrants> {
    #[cfg(target_os = "macos")]
    {
        use crate::tcc;
        tcc::has_gui_session().then(|| tunnel_core::localapi::MacosGrants {
            screen_recording: tcc::screen_recording_granted(),
            accessibility: tcc::accessibility_trusted(),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Wall-clock ms since the epoch — the restart record is compared across
/// process lifetimes, so it cannot be a monotonic clock.
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Does this process run as root (unix) or LocalSystem (Windows)? This is what
/// `roomler status` names beside the mode. Without it, the CLI printed
/// "service (SYSTEM)" for a per-user daemon too, because `mode` reads
/// `Service` for every full node, whatever account it runs as.
fn process_is_privileged() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` reads the caller's own credentials; it cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(windows)]
    {
        crate::win_identity::process_is_local_system()
    }
}

/// Multi-org P1 — one enrollment's live handles, seeded by `run_cmd` and
/// read by `status()`. The `connected` flag is the SAME per-connection
/// `AtomicBool` the org's signaling guard flips; `terminal_error` is written
/// by the org supervisor when its loop stops permanently.
pub struct OrgRuntime {
    pub label: String,
    pub server_url: String,
    pub tenant_id: String,
    pub agent_id: String,
    pub primary: bool,
    pub enabled: bool,
    pub connected: Arc<AtomicBool>,
    pub terminal_error: Arc<Mutex<Option<String>>>,
    pub updates_ignored: Arc<std::sync::atomic::AtomicU32>,
    /// FR-49 — this enrollment's overlay participation (`OrgOverlayMode::wire`).
    ///
    /// A config-level decision rather than a live handle, so it needs no `Arc`;
    /// it is re-seeded whenever a row is, which is also when the config that
    /// decides it was last read.
    pub overlay_mode: &'static str,
    /// FR-103 — the enrollment's LIVE token slot (shared with its loop), so
    /// `OrgStatus.token_expires_at` moves the moment a renewal lands.
    pub token: crate::token_slot::TokenSlot,
    /// #4367 — Unix ms when this org's control socket was last lost (0 =
    /// never): the SAME clock its loop's connected guard stamps
    /// (`signaling::OrgCtx::control_lost_at_ms`). `peers()` puts it on the
    /// mark of each peer it lists for this org while `connected` is false.
    pub control_lost_at_ms: Arc<std::sync::atomic::AtomicU64>,
    /// FR-155 P3-2 — where the enrollment's credentials stand against the
    /// re-key root's daemon carries: its loop's cell
    /// (`signaling::OrgCtx::rekey`), whose word `status()` takes from root's
    /// record when it is asked (#4876). Reads "not reported" on every daemon
    /// that carries none.
    pub credentials: crate::credential_rotation::StatusCell,
}

/// Shared registry of [`OrgRuntime`] rows (primary first).
pub type OrgStatusRegistry = Arc<Mutex<Vec<OrgRuntime>>>;

/// #4367 — the daemon's answer to "does this tenant's overlay runtime still
/// run?" (`overlay::runtime_alive` in an overlay build). See
/// [`DaemonState::for_daemon`].
pub type RuntimeAlive = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Multi-org — each SECONDARY org's live overlay view, by its tenant.
///
/// Each org runs its own [`OverlayRuntime`] publishing to its own `watch`
/// channel; the secondaries' receivers used to be dropped on the floor, so
/// `peers` could only ever show the primary's mesh. Registered through
/// [`org_view`]: at boot for every `[[orgs]]` entry, and on a live join.
pub type OrgViewRegistry = Arc<Mutex<Vec<(String, watch::Sender<OverlayView>)>>>;

/// #4461 — the channel `org`'s overlay runtime publishes its view to. ⚠️ One an
/// org for the daemon's life, never one a loop: the next loop re-attaches the
/// runtime with its channel unread (`overlay::maybe_start`), so a new one could
/// stay empty while the old one holds the org's live peers. ⚠️ By tenant, as the
/// runtimes are kept: `org rm` frees a label for another org, and ends no runtime.
pub fn org_view(
    views: &OrgViewRegistry,
    org: &crate::config::OrgEntry,
) -> watch::Sender<OverlayView> {
    let mut views = views.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, tx)) = views.iter().find(|(t, _)| *t == org.tenant_id) {
        return tx.clone();
    }
    let (tx, _) = watch::channel(OverlayView::default());
    views.push((org.tenant_id.clone(), tx.clone()));
    tx
}

impl DaemonState {
    /// Build from the enrolled config identity + the live handles. `mode` is the
    /// kind of node (today's agent is always the full "be accessed" node →
    /// [`DaemonMode::Service`]; the reach-only user-mode daemon arrives with the
    /// binary unification at P3). The account it runs as is read here, not
    /// passed in: see [`process_is_privileged`].
    ///
    /// #4367 — `runtime_alive` answers, for a tenant, whether its overlay
    /// runtime still runs: `overlay::runtime_alive` in an overlay build, and
    /// `|_| false` in one without the overlay, where nothing is held. `peers()`
    /// asks it before it lists what an org's mesh holds, that org's control
    /// socket up or down. `DaemonState::new` is test-only, so a
    /// production build that composes a state without this answer does not
    /// compile.
    #[allow(clippy::too_many_arguments)] // a daemon-state constructor; grouping would obscure
    pub fn for_daemon(
        node_id: String,
        name: String,
        mode: DaemonMode,
        tenant_id: Option<String>,
        connected: Arc<AtomicBool>,
        overlay: watch::Receiver<OverlayView>,
        consent: crate::consent::ConsentBroker,
        pinger: Option<Arc<dyn NetstackPinger>>,
        tunnel_hub: crate::tunnel::client_mgr::TunnelClientHub,
        rtt_cache: RttCache,
        runtime_alive: RuntimeAlive,
    ) -> Self {
        let privileged = process_is_privileged();
        // #3967 — which half of a Mac this process is, from the process
        // itself, so the daemon's own `run` needs no new switch. Never in a
        // test: a test on a Mac must not reach that Mac's real root daemon.
        let on_a_mac = cfg!(target_os = "macos") && !cfg!(test);
        Self {
            node_id,
            name: Mutex::new(name),
            version: env!("CARGO_PKG_VERSION").to_string(),
            mode,
            privileged,
            tenant_id,
            connected,
            overlay,
            runtime_alive,
            consent,
            rc_sessions: None,
            asks: crate::updater::ask_book(),
            pinger,
            tunnel_hub,
            rtt_cache,
            routes: None,
            config_persist: None,
            write_gate: crate::one_row::write::Gate::off(),
            orgs: None,
            org_views: None,
            remote_config: None,
            self_view: None,
            ephemeral: false,
            no_enrollment: false,
            root_half: crate::consent_relay::Relay::to_the_root_half(),
            macs_per_user_half: on_a_mac && !privileged,
            announcements: (on_a_mac && privileged).then(crate::consent_relay::announcements),
            #[cfg(feature = "recording")]
            recorder: None,
            restart: None,
            // Built once, in `run_cmd`, seconds into the process's life.
            started_at_ms: unix_now_ms(),
            keep_busy_worker: None,
        }
    }

    /// The test states' constructor: [`Self::for_daemon`] with a probe that
    /// says every tenant's overlay runtime runs. Test-only on purpose (#4367):
    /// the daemon's composition has to say how to tell a live data plane from
    /// a dead one.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)] // mirrors `for_daemon`
    pub fn new(
        node_id: String,
        name: String,
        mode: DaemonMode,
        tenant_id: Option<String>,
        connected: Arc<AtomicBool>,
        overlay: watch::Receiver<OverlayView>,
        consent: crate::consent::ConsentBroker,
        pinger: Option<Arc<dyn NetstackPinger>>,
        tunnel_hub: crate::tunnel::client_mgr::TunnelClientHub,
        rtt_cache: RttCache,
    ) -> Self {
        Self::for_daemon(
            node_id,
            name,
            mode,
            tenant_id,
            connected,
            overlay,
            consent,
            pinger,
            tunnel_hub,
            rtt_cache,
            Arc::new(|_: &str| true),
        )
    }

    /// FR-92 — answer the keep-busy verbs from the attached GUI worker of a
    /// supervised Mac. ⚠️ A root caller (`roomler exec <mac> roomler keep-busy
    /// off`) reaches THIS daemon, never the worker's per-user socket, and the
    /// daemon's own engine never runs there: before this, a root `off` stopped
    /// nothing and answered "off" while the worker kept moving the pointer
    /// (field, 0.4.126). With no worker attached, the verbs answer for this
    /// process as before.
    pub fn with_keep_busy_worker(mut self, host: crate::delegate::DelegateHost) -> Self {
        self.keep_busy_worker = Some(host);
        self
    }

    /// FR-92 — a keep-busy verb, answered by the engine that runs keep busy:
    /// a supervised Mac's attached worker, else this process's own.
    async fn keep_busy_answer(&self, off: bool) -> tunnel_core::localapi::KeepBusyInfo {
        if let Some(host) = &self.keep_busy_worker
            && let Some(info) = host
                .ask_worker_keep_busy(off, crate::delegate::KEEP_BUSY_ASK_WAIT)
                .await
        {
            return info;
        }
        crate::keep_busy::answer_local(off).await
    }

    /// FR-84 D3 — attach the restart verb's handle (see [`RestartHandle`]).
    /// The verb reads `local_restart_enabled` through [`Self::with_config_persist`]'s
    /// path, so both must be attached for it to accept anything.
    pub fn with_restart(mut self, restart: RestartHandle) -> Self {
        self.restart = Some(restart);
        self
    }

    /// FR-85 — attach the recorder's supervisor so the recording verbs are
    /// live.
    #[cfg(feature = "recording")]
    pub fn with_recorder(
        mut self,
        recorder: Arc<crate::recording::manager::RecordingManager>,
    ) -> Self {
        self.recorder = Some(recorder);
        self
    }

    /// FR-84 D5b — attach the per-org HTTP registry (server URL + agent
    /// token per enrollment, seeded next to the `OrgRuntime` rows) so the
    /// `Devices` / `Mesh` verbs can ask the org's server. Builder style like
    /// the rest, so `new()`'s call sites stay put.
    pub fn with_org_http(mut self, registry: crate::self_view::OrgHttpRegistry) -> Self {
        self.self_view = Some(Arc::new(crate::self_view::SelfView::new(registry)));
        self
    }

    /// FR-51 P4 — stamp the primary enrollment's ephemeral nature (builder
    /// style like `with_config_persist`, so `new()`'s arg list stays put).
    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    /// FR-43 P3a — this daemon is a GUI worker with no enrollment
    /// ([`Self::no_enrollment`], the field).
    pub fn with_no_enrollment(mut self, no_enrollment: bool) -> Self {
        self.no_enrollment = no_enrollment;
        self
    }

    /// #3864 — a test's root half in place of the root daemon's person
    /// socket ([`Self::root_half`], the field).
    #[cfg(test)]
    pub(crate) fn with_root_half(mut self, root: Arc<dyn crate::consent_relay::RootHalf>) -> Self {
        self.root_half = crate::consent_relay::Relay::new(root);
        self
    }

    /// #3967 — a test's daemon, as a Mac's per-user half or not
    /// ([`Self::macs_per_user_half`], the field).
    #[cfg(test)]
    pub(crate) fn with_macs_per_user_half(mut self, yes: bool) -> Self {
        self.macs_per_user_half = yes;
        self
    }

    /// #3967 — a test's daemon, as a Mac's root half taking announcements
    /// into `book` ([`Self::announcements`], the field).
    #[cfg(test)]
    pub(crate) fn with_announcements(
        mut self,
        book: Arc<crate::consent_relay::Announcements>,
    ) -> Self {
        self.announcements = Some(book);
        self
    }

    /// #3864, #3967 — whether this daemon lists the root half's consent
    /// questions beside its own and sends it the answers to them: a one-row
    /// Mac's worker, or any Mac daemon that runs as a person (a two-row
    /// Mac's per-user half). A Mac with no root half answers nothing on its
    /// person socket's path, so its own list stands, at once.
    fn relays_the_root_half(&self) -> bool {
        self.no_enrollment || self.macs_per_user_half
    }

    /// FR-43 P3a — the answer to a verb only the root half can serve, on a
    /// worker with no enrollment. At once: a verb that needs a server would
    /// otherwise reach the stand-in, which discards it, and hang until its
    /// deadline.
    fn root_half_only(&self, what: &str) -> Option<Response> {
        self.no_enrollment.then(|| Response::Error {
            message: format!(
                "on this Mac the root daemon holds the device's connection to the server, so \
                 {what} goes to it: run this with `sudo`"
            ),
        })
    }

    /// FR-27 — attach the live remote-control session registry, so a thin
    /// client can render "Being viewed by …" and offer a Disconnect. Absent
    /// (tests, and any daemon shape that never runs signalling) ⇒ an empty
    /// list and a `false` disconnect, which is the honest answer there.
    pub fn with_rc_sessions(mut self, sessions: crate::rc_sessions::RcSessionRegistry) -> Self {
        self.rc_sessions = Some(sessions);
        self
    }

    /// FR-151 — a book of asks of the test's own, in place of the process's.
    #[cfg(test)]
    pub(crate) fn with_ask_book(mut self, asks: Arc<crate::updater::AskBook>) -> Self {
        self.asks = asks;
        self
    }

    /// FR-151 — as if this daemon ran as root (or not), for a test.
    #[cfg(test)]
    pub(crate) fn with_privileged(mut self, privileged: bool) -> Self {
        self.privileged = privileged;
        self
    }

    /// Attach the multi-org status registry so `NodeStatus.orgs` is live.
    /// Separate from `new` to keep the constructor's existing call sites
    /// (incl. tests) unchanged.
    pub fn with_orgs(mut self, orgs: OrgStatusRegistry) -> Self {
        self.orgs = Some(orgs);
        self
    }

    /// Multi-org — attach the per-secondary-org overlay views so `peers`
    /// reports EVERY org's mesh, not just the primary's. Absent (or empty) ⇒
    /// single-org behaviour, byte-identical.
    pub fn with_org_views(mut self, views: OrgViewRegistry) -> Self {
        self.org_views = Some(views);
        self
    }

    /// Attach the declared-route reconciler (P6) so the `Route*` verbs are
    /// live. Separate from `new` to keep the constructor's existing call
    /// sites (incl. tests) unchanged.
    pub fn with_routes(mut self, routes: crate::tunnel::route_reconciler::RouteReconciler) -> Self {
        self.routes = Some(routes);
        self
    }

    /// Attach the config write path + the daemon-wide write lock so the
    /// `SetDeviceName` verb can persist — the daemon writes ITS OWN config
    /// (profile-correct under SYSTEM, where an unelevated desktop app's direct
    /// file write is denied). Same load→mutate→save-under-lock discipline as
    /// the route reconciler (P6).
    pub fn with_config_persist(
        mut self,
        path: std::path::PathBuf,
        lock: crate::config::WriteLock,
    ) -> Self {
        self.config_persist = Some((path, lock));
        self
    }

    /// FR-155 P3b (D2) — attach the run's one-row gate: each local change to
    /// the config (the device's name, `ConfigSet`, the external password)
    /// takes it before the write lock. The routes take it in the reconciler.
    pub fn with_write_gate(mut self, gate: crate::one_row::write::Gate) -> Self {
        self.write_gate = gate;
        self
    }

    /// FR-155 P3b — a local change's take of the one-row lock, before its
    /// write lock: waited for `INTERACTIVE_WITHIN`, then the change is refused
    /// with a line that starts with `not_done` and says nothing has changed.
    async fn take_for_change(
        &self,
        not_done: &str,
    ) -> Result<crate::one_row::WritePermit, Response> {
        use crate::one_row::write::{INTERACTIVE_EVERY, INTERACTIVE_WITHIN, refused_line};
        self.write_gate
            .take_within(INTERACTIVE_WITHIN, INTERACTIVE_EVERY, None)
            .await
            .map_err(|_| Response::Error {
                message: refused_line(not_done),
            })
    }

    /// #2092 — this daemon's own lists of browsers, one an enrollment, read
    /// or changed ([`own_browsers`]).
    ///
    /// A reset takes `peer_auth` from `enforce` back to `audit`, saves the
    /// config first and empties the lists after it: ended between the two, the
    /// device meets browsers anew with its old list still there, and never
    /// refuses everyone over an empty one. The
    /// save is made even when this build changes nothing in the file: it puts
    /// this build's word in place of a newer build's, which this one reads as
    /// `audit` and the newer one would find again, over the empty list.
    async fn own_trusted_browsers(&self, ask: BrowsersAsk<'_>) -> Response {
        let Some((path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "the list of browsers is not available on this daemon".into(),
            };
        };
        // FR-155 P3b — the one-row lock first, for a change.
        let _permit = match ask {
            BrowsersAsk::List => None,
            BrowsersAsk::Remove { .. } | BrowsersAsk::Trust { .. } | BrowsersAsk::Reset => {
                match self
                    .take_for_change("the list of browsers was not changed")
                    .await
                {
                    Ok(permit) => Some(permit),
                    Err(refused) => return refused,
                }
            }
        };
        let _guard = lock.lock().await;
        let path = path.clone();
        let remote_config = self.remote_config.clone();
        let request = ask.request();
        let done = tokio::task::spawn_blocking(move || {
            let Some(ask) = BrowsersAsk::of(&request) else {
                return Err("not a question about browsers".to_string());
            };
            let cfg = if ask == BrowsersAsk::Reset {
                let mut cfg =
                    crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
                // An empty list under `enforce` lets nobody in. `off` stays.
                if cfg.peer_auth == PeerAuthPolicy::Enforce {
                    cfg.peer_auth = PeerAuthPolicy::Audit;
                }
                crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
                // The file this save replaced is now the config's last good
                // copy, which a start takes when the config is lost or damaged
                // (#4176): `enforce` over the empty list. Saved once more, the
                // copy has the new word too.
                if let Err(e) = crate::config::save(&path, &cfg) {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "peer-auth: the config's last good copy still has the peer_auth from \
                         before the reset"
                    );
                }
                if let Some(rc) = &remote_config {
                    rc.adopt_peer_auth(cfg.peer_auth);
                }
                cfg
            } else {
                crate::config::load_without_writing(&path)
                    .map_err(|e| format!("loading config: {e:#}"))?
            };
            // The lists are kept by the path the offers are judged with
            // (`peer_auth`'s memory is keyed by it).
            let judged_with = remote_config
                .as_ref()
                .map_or(path.as_path(), |rc| rc.config_path());
            Ok(own_browsers(judged_with, &cfg, ask))
        })
        .await
        .unwrap_or_else(|e| Err(format!("browser list task join: {e}")));
        match done {
            Ok(info) => {
                if ask != BrowsersAsk::List {
                    tracing::info!(
                        reset = ask == BrowsersAsk::Reset,
                        removed = ?info.removed,
                        added = ?info.added,
                        left = info.browsers.len(),
                        problems = ?info.problems,
                        "peer-auth: the list of browsers was changed at the device"
                    );
                }
                Response::TrustedBrowsers(info)
            }
            Err(message) => Response::Error { message },
        }
    }

    /// Attach the daemon's live gate-4 flags so a `ConfigSet` through this
    /// LocalAPI takes effect at the same moment a SERVER push would.
    ///
    /// Without it, `exec_enabled` had an inversion: a pushed change was live
    /// immediately while the owner's own edit sat in the file until the daemon
    /// restarted. Gate 4 is the refusal that belongs to whoever holds the
    /// machine; it cannot be the slower of the two.
    pub fn with_remote_config(
        mut self,
        remote_config: crate::remote_config::RemoteConfigServices,
    ) -> Self {
        self.remote_config = Some(remote_config);
        self
    }

    /// Resolve a `ping` target — a literal overlay IP (either family) or a peer
    /// **name** — against the live mesh view. Mirrors the netstack SOCKS
    /// front's resolver (bare label / first DNS label), but reads the view
    /// `DaemonState` holds. A name resolves to the peer's IPv4 by default, or
    /// its *derived* overlay IPv6 (published by the runtime) with `prefer_v6`;
    /// a literal is used as-is (an unroutable v6 fails cleanly at the send).
    fn resolve_overlay(&self, target: &str, prefer_v6: bool) -> Option<IpAddr> {
        if let Ok(ip) = target.parse::<IpAddr>() {
            return Some(ip);
        }
        let tl = target.to_ascii_lowercase();
        let bare = tl.split('.').next().unwrap_or(&tl).to_string();
        self.overlay.borrow().peers.iter().find_map(|p| {
            let n = p.name.to_ascii_lowercase();
            if !p.name.is_empty() && (n == tl || n == bare) {
                let v4 = p.overlay_ip.as_deref();
                let pick = if prefer_v6 {
                    // Fall back to v4 if no published v6 (shouldn't happen —
                    // the runtime derives one whenever the v4 exists).
                    p.overlay_ip6.as_deref().or(v4)
                } else {
                    v4
                };
                pick.and_then(|s| s.parse::<IpAddr>().ok())
            } else {
                None
            }
        })
    }
}

#[async_trait]
impl LocalApiState for DaemonState {
    fn status(&self) -> NodeStatus {
        // #2551 — ONE borrow of the overlay view, dropped before the literal.
        // A field that borrowed it would hold that read guard until the whole
        // literal was built, so ten such fields took ten nested read locks.
        // tokio's watch lock parks a new reader once a writer waits: the
        // overlay runtime publishing between two of them deadlocked this
        // thread and the runtime, and every later borrow (the heartbeat's
        // included) parked behind them until the watchdog killed the worker.
        let view = self.overlay.borrow();
        let overlay_ip = view.self_ip.clone();
        let overlay_ip6 = view.self_ip6.clone();
        let exit_node = view.exit_node.clone();
        let route_offer_withheld = view.route_offer_withheld.clone();
        let route_offered_late = view.route_offered_late.clone();
        let host_firewall = view.host_firewall.clone();
        let dns = view.dns.clone();
        let srflx = view.srflx.clone();
        let warm_relay = view.warm_relay.clone();
        let direct_socks = view.direct_socks.clone();
        let derp_inbound_drops = view.derp_inbound_drops;
        drop(view);
        // #3781 — a Windows tray too old to connect to this daemon, read fresh:
        // the service host may have just refreshed it. #3814: before the
        // literal, so no field's lock is held across its file and registry reads.
        #[cfg(target_os = "windows")]
        let companion_too_old = crate::companion::too_old_here();
        #[cfg(not(target_os = "windows"))]
        let companion_too_old = None;
        // #4876 — root's `rekey.json`, read once for every row whose loop
        // carries the re-key, through the first such row's reader, with no
        // lock held: each such row's `credentials` is what the record holds
        // now. A daemon with no such row reads nothing.
        let rekey_reader = self.orgs.as_ref().and_then(|reg| {
            let rows = reg.lock().ok()?;
            rows.iter().find_map(|o| o.credentials.reader())
        });
        let rekey = crate::credential_rotation::Snapshot::read(rekey_reader.as_ref());
        // #5363 — whether the DNS steers stand, and what the interface holds beside the
        // address worked out for it: read now, for the runtime publishes in its own time.
        #[cfg(feature = "overlay-l3")]
        let (exit_node, dns) = tunnel_core::overlay::dns::as_they_stand(exit_node, dns);
        #[cfg(all(target_os = "linux", feature = "overlay-l3"))]
        let overlay_ip6_held = overlay_ip6
            .as_deref()
            .and_then(|ip| tunnel_core::overlay::link_v6::holds(ip.parse().ok()?));
        #[cfg(not(all(target_os = "linux", feature = "overlay-l3")))]
        let overlay_ip6_held = None;
        NodeStatus {
            node_id: self.node_id.clone(),
            name: self.name.lock().map(|n| n.clone()).unwrap_or_default(),
            version: self.version.clone(),
            mode: self.mode,
            privileged: Some(self.privileged),
            tenant_id: self.tenant_id.clone(),
            // The overlay IP the runtime last assigned us — a stable identity,
            // so it's kept even across a brief disconnect.
            overlay_ip,
            overlay_ip6,
            overlay_ip6_held,
            overlay_v4_blocks: tunnel_core::overlay_footprint::v4_cidrs(), // #4591, never lent
            ice_host_ipv6: Some(tunnel_core::transport::host_v6::switch_on()), // #4947 R2
            // #2892 — its own, until `person_socket::with_machine_network`
            // lends a Mac's per-user half the root half's and says so.
            network_from: None,
            connected: self.connected.load(Ordering::Relaxed),
            // FR-55 P4 — what the power keeper holds right now.
            power: crate::power::local_status(),
            // FR-51 P4 — the primary enrollment's nature, stamped at startup.
            ephemeral: self.ephemeral,
            // P5/S4 — exit-node routing status the overlay runtime published.
            exit_node,
            // FR-97 P0b — why this node offers no routes it was configured to.
            route_offer_withheld,
            route_offered_late,
            host_firewall,
            // S1b — the config file this daemon actually loaded, so the
            // desktop stops guessing which copy is live.
            config_path: self
                .config_persist
                .as_ref()
                .map(|(p, _)| p.display().to_string()),
            // #3387 — the person's own worker, which a machine-wide service
            // runs while the machine has no enrollment SYSTEM can open.
            #[cfg(target_os = "windows")]
            waiting_for_machine_enrollment: crate::win_service::system_context_waiting(),
            #[cfg(not(target_os = "windows"))]
            waiting_for_machine_enrollment: false,
            // S2 — MagicDNS status the overlay runtime published.
            dns,
            // NAT-traversal — the srflx gather outcome. Empty candidates means
            // this node can't hole-punch and reads as UDP-blocked to every peer.
            srflx,
            // FR-33 — captured LAN prefixes, from the process-wide netstate
            // snapshot (a HOST property, like netcheck). `None` when the
            // monitor is not running, or not up yet (#3471)
            // — and, since 2026-09-06, also when the
            // operator switched the probe OFF: an empty list read as `clear`
            // in the field (CORPLAP-3, kill-switch cycle), the same word as a
            // genuinely clear host. The probe flag travels separately so a
            // new CLI can say "probe OFF" instead of going silent.
            #[cfg(feature = "overlay-l3")]
            lan_captures: if tunnel_core::env::flag("OVERLAY_LAN_CAPTURE_PROBE", true) {
                tunnel_core::overlay::netstate::snapshot().map(|s| {
                    s.lan_captures
                        .iter()
                        .map(|c| tunnel_core::localapi::LanCaptureStatus {
                            prefix: c.prefix.clone(),
                            owner: c.owner.clone(),
                            via: c.via_ifref.clone(),
                            via_name: c.via_name.clone(),
                        })
                        .collect()
                })
            } else {
                None
            },
            #[cfg(feature = "overlay-l3")]
            lan_capture_probe: tunnel_core::overlay::netstate::snapshot()
                .map(|_| tunnel_core::env::flag("OVERLAY_LAN_CAPTURE_PROBE", true)),
            #[cfg(not(feature = "overlay-l3"))]
            lan_captures: None,
            #[cfg(not(feature = "overlay-l3"))]
            lan_capture_probe: None,
            // FR-47 — the last join the server refused, if any. Read from the
            // process-wide slot rather than the overlay view: a refusal means
            // the runtime never came up, so there is no view to carry it.
            //
            // Feature-gated like `lan_captures` above, because `crate::overlay`
            // itself is: a signalling-only build has no overlay module and can
            // never be refused a join it does not attempt, so `None` there is
            // the truth rather than a stub.
            #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
            join_refusal: crate::overlay::last_join_refusal(),
            #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
            join_refusal: None,
            // C4 stage 1 — the warm TURN/UDP allocation's state.
            warm_relay,
            // B4 — the measured capability vector, read straight from the
            // process-wide netcheck slot (a HOST property; no runtime
            // threading needed). The slot lives behind tunnel-core's
            // `overlay-l3` feature; a signalling-only build reports None
            // exactly like a pre-B4 daemon.
            #[cfg(feature = "overlay-l3")]
            netcheck: tunnel_core::overlay::netcheck::current().map(|(v, age)| {
                tunnel_core::localapi::NetcheckStatus {
                    stun_udp: v.stun_udp,
                    relay_band_udp: v.relay_band_udp,
                    derp_ws_ok: v.derp_ws_ok,
                    nat: v.nat,
                    age_s: age.as_secs(),
                }
            }),
            #[cfg(not(feature = "overlay-l3"))]
            netcheck: None,
            // Multi-org P1 — one row per enrollment; empty (and omitted on
            // the wire) for a single-org daemon or a state built without
            // the registry.
            orgs: self
                .orgs
                .as_ref()
                .map(|reg| {
                    reg.lock()
                        .map(|rows| {
                            rows.iter()
                                .map(|o| tunnel_core::localapi::OrgStatus {
                                    label: o.label.clone(),
                                    server_url: o.server_url.clone(),
                                    tenant_id: (!o.tenant_id.is_empty())
                                        .then(|| o.tenant_id.clone()),
                                    agent_id: (!o.agent_id.is_empty()).then(|| o.agent_id.clone()),
                                    primary: o.primary,
                                    enabled: o.enabled,
                                    connected: o.connected.load(Ordering::Relaxed),
                                    terminal_error: o
                                        .terminal_error
                                        .lock()
                                        .ok()
                                        .and_then(|t| t.clone()),
                                    updates_ignored: o.updates_ignored.load(Ordering::Relaxed),
                                    overlay_mode: o.overlay_mode.to_string(),
                                    token_expires_at: crate::token_renewal::expires_at(
                                        &o.token.get(),
                                    ),
                                    credentials: o.credentials.word(&o.label, &rekey),
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .unwrap_or_default(),
            // PR-B1 — per-socket receive liveness + band-walk tripwire.
            direct_socks,
            // #32 — the `/derp` inbound-drop counters, verbatim from the
            // overlay view. `None` when the overlay is not running.
            derp_inbound_drops,
            // FR-139 — read beside them: what the unrouted frames came to.
            follow_verdicts: Some((
                tunnel_core::evidence::FOLLOW_STAY.load(Ordering::Relaxed),
                tunnel_core::evidence::FOLLOW_MOVED.load(Ordering::Relaxed),
                tunnel_core::evidence::FOLLOW_GONE.load(Ordering::Relaxed),
                tunnel_core::evidence::FOLLOW_LEGACY.load(Ordering::Relaxed),
            )),
            direct_bind_walks: Some(
                tunnel_core::evidence::DIRECT_BIND_WALKS.load(Ordering::Relaxed),
            ),
            roam_adoptions: Some(tunnel_core::evidence::ROAM_ADOPTIONS.load(Ordering::Relaxed)),
            // FR-68 — route-guard evidence, read together so two snapshots can
            // be diffed as one reading. Always Some: a zero here is a real
            // measurement (a quiet host, or a platform whose guard is a no-op),
            // not an absence.
            route_guard: Some((
                tunnel_core::evidence::ROUTE_EVICTIONS.load(Ordering::Relaxed),
                tunnel_core::evidence::ROUTE_SIBLING_SPARES.load(Ordering::Relaxed),
                tunnel_core::evidence::ROUTE_WAVES.load(Ordering::Relaxed),
                tunnel_core::evidence::FORCED_REVALIDATIONS.load(Ordering::Relaxed),
            )),
            // #1282 — read alongside route_guard so one snapshot is internally
            // consistent: tick + event should equal route_guard's wave total.
            route_wave_arms: Some((
                tunnel_core::evidence::ROUTE_WAVES_TICK.load(Ordering::Relaxed),
                tunnel_core::evidence::ROUTE_WAVES_EVENT.load(Ordering::Relaxed),
            )),
            // #1328 — same snapshot, because the number only means something
            // next to the eviction count it is supposed to be bounding.
            route_yields: Some(tunnel_core::evidence::ROUTE_YIELDS.load(Ordering::Relaxed)),
            // #1282 — read next to route_wave_arms: pulled ≈ tick is a guard
            // that keeps re-arming itself.
            route_wave_pulls: Some(
                tunnel_core::evidence::ROUTE_WAVES_PULLED.load(Ordering::Relaxed),
            ),
            disco_answered: Some(tunnel_core::evidence::DISCO_ANSWERED.load(Ordering::Relaxed)),
            // FR-19 — present ONLY when the responder actually bound, so a
            // failed bind reads as "no relay here" rather than a phantom one.
            //
            // Gated to match `relay_server` itself: a build without the overlay
            // features has no responder to report, and this file DOES compile
            // in those lanes (ffmpeg-encoder, vp9-444), which a local check run
            // only with `--features overlay-l3` will not reveal.
            #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
            org_relay: crate::relay_server::status().map(|(listening, c)| {
                tunnel_core::localapi::OrgRelayStatus {
                    listening,
                    answered: c.answered,
                    refused_not_shaped: c.refused_not_shaped,
                    refused_not_probe: c.refused_not_probe,
                    refused_rate_limited: c.refused_rate_limited,
                }
            }),
            #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
            org_relay: None,
            // FR-46 — what this daemon has actually READ through a retired
            // prefix. Always `Some`, never `None`, on a daemon new enough to
            // have the field: `None` is reserved for "this daemon predates the
            // field", and reporting it for an empty set would make an answered
            // question indistinguishable from an unanswerable one.
            legacy_env_uses: Some(tunnel_core::env::legacy_env_uses()),
            retired_env_present: Some(tunnel_core::env::retired_env_present()),
            // FR-84 D3 — which process answered, so a client waiting out a
            // restart knows the relaunched daemon from the one that is leaving.
            pid: Some(std::process::id()),
            started_at_ms: Some(self.started_at_ms),
            // FR-84 D4 — where a drop would land right now: the configured
            // folder when it passes for THIS writer and the user logged in
            // at this moment, else the default ladder. From a cache that is
            // refreshed off this thread — this is a sync read on the async
            // dispatch, and the honest answer needs the disk.
            files_dir: crate::files::effective_files_dir(),
            // #3164 — this process's own grants, for the menu-bar app's card.
            macos_grants: macos_grants_now(),
            // FR-67 P3 — what the last install came to, read from the record
            // on every answer (a sync read of a 400-byte file). Never cached:
            // on Windows the verdict lands after this process started.
            last_install: Some(crate::post_install::last_install_status()),
            // #3373 — this daemon's own notice, read on every answer.
            attention: crate::notify::attention_to_tell(),
            // FR-43 P3c — the GUI worker this Mac's root daemon supervises.
            gui_worker: self
                .keep_busy_worker
                .as_ref()
                .map(crate::delegate::DelegateHost::worker_status),
            companion_too_old,
        }
    }

    fn encoder_caps(&self) -> Option<tunnel_core::localapi::EncoderCapsSummary> {
        // FR-84 D4 — the probe's CACHED result and nothing else. This answers
        // every Overview poll; `caps::detect()` here would spawn the probe
        // children — vendor driver code — from a control-surface read on any
        // host that has not reached its server yet.
        Some(crate::encode::caps::summarize_cached())
    }

    async fn update_holds(&self) -> Option<tunnel_core::localapi::UpdateHoldsInfo> {
        crate::update_holds::here().await
    }

    fn live_work(&self) -> Option<tunnel_core::localapi::LiveWorkInfo> {
        // FR-151 — what an install that restarts this daemon would cut, as
        // its own update gate reads it (`busy::now`), and the newest ask it
        // recorded. A shape without signalling has no session registry, and
        // so no sessions: its other work is still counted.
        let busy = match &self.rc_sessions {
            Some(sessions) => crate::busy::now(sessions),
            None => crate::busy::now(&crate::rc_sessions::RcSessionRegistry::new()),
        };
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Some(tunnel_core::localapi::LiveWorkInfo {
            rc_sessions: count(busy.rc_sessions),
            ssh_connections: count(busy.ssh_connections),
            exec_runs: count(busy.exec_runs),
            work: count(busy.work),
            tunnel_flows: count(busy.tunnel_flows),
            net_transition: busy.net_transition,
            ask_age_secs: self.asks.age_secs(std::time::SystemTime::now()),
        })
    }

    fn ask_for_update(&self) -> Result<(), String> {
        // FR-151 — only the person's own daemon records the person's ask: a
        // root daemon's record lets an update install over everything, so a
        // root daemon's record is only ever an operator's push.
        if self.privileged {
            return Err(
                "this daemon runs as root and records no person's ask for an \
                        update; ask the daemon of your own account"
                    .into(),
            );
        }
        self.asks.record(crate::updater::AskedBy::Person);
        Ok(())
    }

    fn peers(&self) -> Vec<PeerInfo> {
        // #4367 — each org's list is decided by ITS OWN control socket
        // ([`Listing`]). The overlay runtime outlives the socket (rc.307): while
        // a socket is down, its org's mesh keeps carrying sessions, so the list
        // is what that mesh still holds, each peer marked as last known. Only
        // an org that ended, or whose runtime is gone, lists none. This used to
        // return nothing whenever the PRIMARY's socket was down, which hid
        // every org's peers through the primary's outage and listed a
        // secondary's as live through its own.
        //
        // The rows are copied out before any view is read, and the views are
        // borrowed one at a time (#2551: never two `borrow()`s at once).
        let gates: Option<Vec<OrgGate>> = self.orgs.as_ref().map(|o| {
            o.lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(OrgGate::of)
                .collect()
        });
        let primary_gate = gates
            .as_ref()
            .and_then(|rows| rows.iter().find(|g| g.primary));
        // The primary row shares this flag; a test state may have no rows.
        let primary_connected = self.connected.load(Ordering::Acquire);
        let primary = Listing::of(
            primary_connected,
            primary_gate.map_or(0, |g| g.lost_at_ms.load(Ordering::Relaxed)),
            primary_gate.is_some_and(|g| g.ended),
            || (self.runtime_alive)(self.tenant_id.as_deref().unwrap_or("")),
        );
        let primary_view = self.overlay.borrow().peers.clone();
        let mut peers = primary.apply(primary_view);
        // Multi-org — append every SECONDARY org's mesh, labelled. Each org
        // runs its own overlay engine with a DISJOINT peer set and address
        // space, so without the label a merged list is ambiguous (the same
        // host can appear once per shared org under different overlay IPs).
        // Only stamp when there IS more than one org, so a single-org daemon's
        // output stays byte-identical.
        if let Some(views) = &self.org_views {
            let views = views.lock().unwrap_or_else(|e| e.into_inner());
            if !views.is_empty() {
                let primary_label =
                    primary_gate.map_or_else(|| "primary".to_string(), |g| g.label.clone());
                for p in &mut peers {
                    p.org = primary_label.clone();
                }
                for (tenant, view) in views.iter() {
                    // The org's own row decides, and names it. It is found by
                    // tenant, as the org's runtime is (#4461): `org rm` frees a
                    // label while the daemon runs on, and another org may take
                    // it. The newest row that lists anything: an org back under
                    // another label has two, and an entry the config repeats has
                    // one that never runs. A view whose org has no row any more
                    // belongs to an org that is gone.
                    let rows = gates.iter().flatten().rev();
                    let Some((gate, listing)) = rows
                        .filter(|g| !g.primary && g.tenant_id == *tenant)
                        .map(|g| (g, g.listing(&self.runtime_alive)))
                        .find(|(_, listing)| *listing != Listing::Nothing)
                    else {
                        continue;
                    };
                    let mut org_peers = listing.apply(view.borrow().peers.clone());
                    for p in &mut org_peers {
                        p.org = gate.label.clone();
                    }
                    peers.extend(org_peers);
                }
            }
        }
        // P3b-3: overlay a peer as `Tunnel` when its WG carrier is down and the
        // daemon reaches its backing agent via a live tunnel flow.
        apply_tunnel_override(&mut peers, &self.tunnel_hub.active_flow_agent_ids());
        // P3b-3: fill `rtt_ms` from the ICMP prober cache (netstack nodes via
        // the userspace pinger; OS-TUN nodes via `OsPinger` since P8-cosmetics).
        // A stale entry (peer stopped answering) is dropped so the column fades
        // to "—" rather than lying. Empty cache (prober warming up) → `None`.
        if let Ok(cache) = self.rtt_cache.lock()
            && !cache.is_empty()
        {
            for p in &mut peers {
                if let Some(ip) = p.overlay_ip.as_deref()
                    && let Some((ms, at)) = cache.get(ip)
                    && at.elapsed() < RTT_STALE
                {
                    p.rtt_ms = Some(*ms);
                }
            }
        }
        peers
    }

    fn flows(&self) -> Vec<FlowInfo> {
        // P3b-2 PR-C: the tunnel data plane folded into the daemon — report the
        // supervised forwards / SOCKS5 listeners it originates over its agent WS.
        self.tunnel_hub.flows_snapshot()
    }

    fn consent_pending(&self) -> Vec<ConsentRequest> {
        // Read the broker's OWN sentinel dir — resolved in-process, so it's the
        // daemon's real profile even under SystemContext, where the interactive-
        // user tray reading the dir directly would look in the WRONG profile (the
        // P2b bug fix). Same parse the tray's cmd_get_pending_consents used to do.
        //
        // P2b review L2: the scan is bounded. Only the daemon writes here, so
        // dozens of pendings would already be a bug — but this fn runs on every
        // tray/CLI poll (~750 ms cadence), and an unbounded read-parse loop over
        // a corrupted / adversarially stuffed directory must not turn the
        // LocalAPI thread into an I/O grinder.
        const MAX_PENDING_SCAN: usize = 64;
        // #3939 — no folder: the file channel is off, and the broker holds
        // each question's marker itself.
        let Some(dir) = self.consent.sentinel_dir() else {
            return self.consent.pending_in_memory();
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new(); // dir not created yet ⇒ nothing pending
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            if out.len() >= MAX_PENDING_SCAN {
                tracing::warn!(
                    cap = MAX_PENDING_SCAN,
                    "localapi: consent_pending hit the scan cap — sentinel dir has \
                     implausibly many pending entries, truncating the listing"
                );
                break;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("pending") {
                continue;
            }
            if let Ok(body) = std::fs::read_to_string(&path)
                && let Ok(pc) = serde_json::from_str::<ConsentRequest>(&body)
            {
                out.push(pc);
            }
        }
        out
    }

    fn consent_decide(&self, session_id: &str, allow: bool) -> bool {
        // SECURITY: the session id becomes a sentinel FILE NAME, so reject
        // anything that isn't a 24-char hex ObjectId before it's used (path-
        // traversal / injection guard). The pipe SDDL already limits WHO can call
        // this (SYSTEM + Administrators + interactive user, ≥ medium integrity).
        if !is_hex_object_id(session_id) {
            tracing::warn!(
                session = %session_id,
                "localapi: rejecting consent decision — session id is not a 24-char hex ObjectId"
            );
            return false;
        }
        // Record via the LIVE broker: honored ONLY if the session is actively
        // being prompted (no pre-approval / confused-deputy — the decision is an
        // answer to a question the broker is currently asking).
        self.consent.record_decision(session_id, allow)
    }

    fn rc_sessions(&self) -> Vec<tunnel_core::localapi::RcSessionInfo> {
        self.rc_sessions
            .as_ref()
            .map(|r| r.list_for_client())
            .unwrap_or_default()
    }

    /// #2531 — and noted as `uid`'s read: what shows the being-viewed notice
    /// (`indicator::notify::viewing`) that their companion is listening.
    fn rc_sessions_for_person(&self, uid: u32) -> Vec<tunnel_core::localapi::RcSessionInfo> {
        self.rc_sessions
            .as_ref()
            .map(|r| r.list_for_person(uid))
            .unwrap_or_default()
    }

    fn rc_disconnect(&self, session_id: &str) -> bool {
        // Same guard as `consent_decide`, and for the same reason: the id
        // reaches a lookup keyed by `ObjectId`, and refusing a malformed one up
        // front keeps the failure legible instead of an opaque "no such
        // session". The pipe SDDL already limits WHO may call this.
        if !is_hex_object_id(session_id) {
            tracing::warn!(
                session = %session_id,
                "localapi: rejecting rc disconnect — session id is not a 24-char hex ObjectId"
            );
            return false;
        }
        let Ok(oid) = bson::oid::ObjectId::parse_str(session_id) else {
            return false;
        };
        match &self.rc_sessions {
            Some(reg) => reg.disconnect(&oid, crate::rc_sessions::Via::LocalApi),
            None => false,
        }
    }

    async fn ping(&self, target: &str, timeout_ms: u64, prefer_v6: bool) -> Response {
        let Some(pinger) = self.pinger.clone() else {
            // No daemon reaches this. The daemon builds one pinger and always
            // passes it (`app.rs:5090-5099`): the netstack's where the
            // userspace stack runs, and the OS's ICMP (`OsPinger`) on every
            // other node, OS-TUN or no overlay at all, so `roomler ping` pings
            // on every node. Before that fallback (S1b) an OS-TUN node came
            // here, and its words sent the operator to the system `ping` and
            // to netstack mode; they stayed after the reason went.
            // Only a test's state, built with `None`, has no pinger; its
            // tests read only that `ping` answers an error.
            return Response::Error {
                message: "this daemon has no pinger".into(),
            };
        };
        let Some(ip) = self.resolve_overlay(target, prefer_v6) else {
            return Response::Error {
                message: format!("no overlay peer named '{target}' — try an overlay IP or `peers`"),
            };
        };
        let timeout = Duration::from_millis(if timeout_ms == 0 { 3000 } else { timeout_ms });
        match pinger.ping(ip, timeout).await {
            Ok(rtt) => Response::Pong {
                target: target.to_string(),
                overlay_ip: ip.to_string(),
                rtt_micros: rtt.as_micros() as u64,
            },
            Err(message) => Response::Error { message },
        }
    }

    async fn create_forward(
        &self,
        node: &str,
        local: u16,
        remote: &str,
        transport: &str,
        start_transport: &str,
    ) -> Response {
        if let Some(refused) = self.root_half_only("a forward") {
            return refused;
        }
        match self
            .tunnel_hub
            .create_forward(node, local, remote, transport, start_transport)
            .await
        {
            Ok(id) => Response::FlowCreated { id },
            Err(message) => Response::Error { message },
        }
    }

    async fn create_socks5(&self, node: &str, local: u16, transport: &str) -> Response {
        if let Some(refused) = self.root_half_only("a SOCKS5 listener") {
            return refused;
        }
        match self.tunnel_hub.create_socks5(node, local, transport).await {
            Ok(id) => Response::FlowCreated { id },
            Err(message) => Response::Error { message },
        }
    }

    fn kill_flow(&self, id: &str) -> bool {
        self.tunnel_hub.kill_flow(id)
    }

    fn route_list(&self) -> Vec<tunnel_core::localapi::RouteInfo> {
        self.routes.as_ref().map(|r| r.list()).unwrap_or_default()
    }

    async fn route_add(&self, route: tunnel_core::localapi::RouteDescriptor) -> Response {
        if let Some(refused) = self.root_half_only("a declared route") {
            return refused;
        }
        let Some(routes) = self.routes.as_ref() else {
            return Response::Error {
                message: "declared routes are not available on this daemon".into(),
            };
        };
        match routes.add(route).await {
            Ok(route) => Response::RouteAdded { route },
            Err(message) => Response::Error { message },
        }
    }

    async fn set_device_name(&self, name: &str) -> Response {
        if let Some(refused) = self.root_half_only("the device's name") {
            return refused;
        }
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Response::Error {
                message: "device name is empty".into(),
            };
        }
        if trimmed.len() > 64 {
            return Response::Error {
                message: "device name is too long (max 64 characters)".into(),
            };
        }
        let Some((path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "renaming is not supported on this node".into(),
            };
        };
        // Same discipline as the route reconciler: hold the daemon-wide write
        // lock across load→mutate→save so a concurrent config writer (route
        // add, graceful shutdown) can't have its field dropped by our
        // full-struct save. Load FRESH — the boot-time snapshot may be stale.
        // FR-155 P3b — the one-row lock first.
        let _permit = match self
            .take_for_change("the device's name was not changed")
            .await
        {
            Ok(permit) => permit,
            Err(refused) => return refused,
        };
        let _guard = lock.lock().await;
        let path = path.clone();
        let new_name = trimmed.to_string();
        let saved = tokio::task::spawn_blocking(move || {
            let mut cfg = crate::config::load(&path)
                .map_err(|e| format!("loading config for rename: {e:#}"))?;
            cfg.machine_name = new_name.clone();
            crate::config::save(&path, &cfg)
                .map_err(|e| format!("saving renamed config: {e:#}"))?;
            Ok::<String, String>(new_name)
        })
        .await
        .unwrap_or_else(|e| Err(format!("rename task join: {e}")));
        match saved {
            Ok(name) => {
                if let Ok(mut live) = self.name.lock() {
                    live.clone_from(&name);
                }
                tracing::info!(%name, "localapi: device renamed (announced on next reconnect)");
                Response::DeviceNameSet { name }
            }
            Err(message) => Response::Error { message },
        }
    }

    async fn route_remove(&self, id: &str) -> Response {
        let Some(routes) = self.routes.as_ref() else {
            return Response::Error {
                message: "declared routes are not available on this daemon".into(),
            };
        };
        match routes.remove(id).await {
            Ok(ok) => Response::RouteRemoved { ok },
            Err(message) => Response::Error { message },
        }
    }

    async fn route_set_enabled(&self, id: &str, enabled: bool) -> Response {
        let Some(routes) = self.routes.as_ref() else {
            return Response::Error {
                message: "declared routes are not available on this daemon".into(),
            };
        };
        match routes.set_enabled(id, enabled).await {
            Ok(ok) => Response::RouteUpdated { ok },
            Err(message) => Response::Error { message },
        }
    }

    /// FR-84 D1 — the atomic route edit; the reconciler's `replace` owns the
    /// validation and the one-write persistence.
    async fn route_update(&self, route: tunnel_core::localapi::RouteDescriptor) -> Response {
        if let Some(refused) = self.root_half_only("a declared route") {
            return refused;
        }
        let Some(routes) = self.routes.as_ref() else {
            return Response::Error {
                message: "declared routes are not available on this daemon".into(),
            };
        };
        match routes.replace(route).await {
            Ok(route) => Response::RouteReplaced { route },
            Err(message) => Response::Error { message },
        }
    }

    /// S2 — the editable config surface. Values come from a FRESH load of
    /// the daemon's own config file, so pending not-yet-restarted edits
    /// show (the boot-time snapshot would lie after a `ConfigSet`).
    async fn config_entries(&self) -> Response {
        let Some((path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "config editing is not available on this daemon".into(),
            };
        };
        let _guard = lock.lock().await;
        let path = path.clone();
        // FR-155 P3b — a read writes nothing, so it takes no one-row lock.
        let loaded = tokio::task::spawn_blocking(move || {
            crate::config::load_without_writing(&path).map_err(|e| format!("loading config: {e:#}"))
        })
        .await
        .unwrap_or_else(|e| Err(format!("config load task join: {e}")));
        match loaded {
            Ok(cfg) => {
                let mut entries = crate::config_surface::entries(&cfg);
                // #2092 — a one-row Mac's worker shows the root half's word on
                // browsers, which is the one in force, and not its own file's.
                if self.no_enrollment
                    && let RootReply::Answer(answer) =
                        self.root_half.browsers(&Request::ConfigGet).await
                    && let Response::ConfigEntries(theirs) = *answer
                    && let Some(theirs) = theirs.into_iter().find(|e| e.key == "peer_auth")
                    && let Some(own) = entries.iter_mut().find(|e| e.key == "peer_auth")
                {
                    *own = theirs;
                }
                Response::ConfigEntries(entries)
            }
            Err(message) => Response::Error { message },
        }
    }

    /// S2 — set/clear one editable key. Same write discipline as
    /// [`set_device_name`](Self::set_device_name): daemon-wide write lock
    /// across load→apply→save so a concurrent config writer can't have
    /// its field dropped by our full-struct save. Validation is
    /// per-key in [`crate::config_surface::apply`]; a validation error
    /// leaves the file untouched.
    async fn config_set(&self, key: &str, value: Option<&str>) -> Response {
        // #2092 — a one-row Mac's worker judges no browser: the root half
        // does, so the word is its to take, and its answer is the answer.
        if key == "peer_auth" && self.no_enrollment {
            return match self.root_half.browsers(&peer_auth_set(value)).await {
                RootReply::Answer(answer) => *answer,
                RootReply::Gone | RootReply::NoAnswer(_) => Response::Error {
                    message: "Nothing was changed: this Mac's root daemon, which checks the \
                              browsers, did not answer. Try again."
                        .into(),
                },
            };
        }
        let Some((path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "config editing is not available on this daemon".into(),
            };
        };
        // FR-84 D4 — `files_dir` names a folder this daemon will WRITE
        // remote-supplied files into, as the identity it runs under. The
        // surface's `apply` checks the shape; placement (a SYSTEM/root
        // writer stays inside the active user's profile — the pipe admits
        // interactive non-admins) and creatable-and-writable need THIS
        // process's identity and its disk, so they run here, before
        // anything is persisted: a refused value is never saved to be
        // silently ignored at use time, and the reason goes back verbatim.
        // #3769 — who that is (on a Linux system install, the person at
        // seat0: logind, then the account database) is asked once, and the
        // check runs, BEFORE the write lock: neither needs the file, and a
        // slow lookup held under the lock held every other config read and
        // write behind it.
        let mut files = if key == "files_dir" {
            match crate::files::FilesDirSet::check(value).await {
                Ok(files) => Some(files),
                Err(message) => return Response::Error { message },
            }
        } else {
            None
        };
        // FR-155 P3b — the one-row lock first.
        let _permit = match self
            .take_for_change(&format!("{key} was not changed"))
            .await
        {
            Ok(permit) => permit,
            Err(refused) => return refused,
        };
        let _guard = lock.lock().await;
        let path = path.clone();
        // FR-164 — only a set OF `lock_from_session` (equality, never a
        // prefix) re-seeds how the console's lock is read, as `files_dir`'s
        // rule below (#2886): a hand edit of the file is picked up at the next
        // start, as every other key's.
        let reseed_lock = key == "lock_from_session";
        // FR-164 P2a — and only a set OF `lock_one_flight` re-seeds how the
        // lock readings wait, by the same rule.
        let reseed_one_flight = key == "lock_one_flight";
        // #4853 — and only a set OF `lock_on_end_grace` re-seeds whether a
        // dropped session's lock waits, by the same rule.
        let reseed_grace = key == "lock_on_end_grace";
        let key = key.to_string();
        let value = value.map(str::to_string);
        let reseed_files = files.is_some();
        // #2092 — the lists by the path the offers are judged with.
        let judged_with = self
            .remote_config
            .as_ref()
            .map_or_else(|| path.clone(), |rc| rc.config_path().to_path_buf());
        let saved = tokio::task::spawn_blocking(move || {
            let mut cfg =
                crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
            crate::config_surface::apply(&mut cfg, &key, value.as_deref())?;
            // #2092 — `enforce` over a list with nobody on it would shut
            // everyone out, so it is refused before the save.
            let notes = if key == "peer_auth" && cfg.peer_auth == PeerAuthPolicy::Enforce {
                enforce_notes(&judged_with, &cfg)
                    .map_err(|why| format!("peer_auth was not changed: {why}."))?
            } else {
                Vec::new()
            };
            crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
            // FR-84 D4 — `files_dir` is LIVE: every transfer reads the
            // process-global this re-seeds, so the next drop already uses
            // the new folder. Only a set OF `files_dir` re-seeds it (#2886):
            // `files.rs` says a hand edit of the file is picked up at the
            // next start, exactly as every other key, so a set of some other
            // key must not make one live — and in a binary of parallel
            // tests, every other `config_set` was resetting the global under
            // the test that had just set it (the "re-seeded for the next
            // drop" flake).
            if reseed_files {
                crate::files::set_files_dir(cfg.files_dir.clone());
            }
            let mut entry = crate::config_surface::entry_for(&cfg, &key)
                .ok_or_else(|| format!("unknown config key {key:?}"))?;
            entry.notes = notes;
            Ok((entry, cfg))
        })
        .await
        .unwrap_or_else(|e| Err(format!("config set task join: {e}")));
        match saved {
            Ok((mut entry, cfg)) => {
                // #3769 — what `files_dir` was saved as, and its generation,
                // read under the lock: the status answer is published for it
                // only while it is still the configured value.
                if let Some(files) = files.as_mut() {
                    files.saved();
                }
                // Re-seed the LIVE gate-4 flags from what was just written,
                // still under the write lock. Everything else on this surface
                // genuinely is restart-required; `exec_enabled` and
                // `remote_config_enabled` are not, and leaving them stale here
                // would mean a SERVER push took effect faster than the owner's
                // own decision (docs/remote-config.md).
                if let Some(rc) = self.remote_config.as_ref() {
                    rc.adopt_local(&cfg);
                }
                // (`files_dir` was re-seeded on the blocking thread above.)
                // FR-85 P3b — the remote-recording gates are live the same
                // way, and an OFF stops a remote recording in progress. The
                // console gate on `record_*` keys has already run.
                #[cfg(feature = "recording")]
                crate::recording::remote::adopt(&cfg);
                // FR-92 — keep busy's owner gate is live too: off stops a
                // keep-busy in progress and refuses a new one, and the cap
                // word follows on the next heartbeat.
                crate::keep_busy::set_device_enabled(cfg.keep_busy_enabled);
                // FR-99 P1b — and privacy mode's: off takes every curtain that
                // is up down (the viewer is told why), and `privacy-mode`
                // leaves the caps on the next heartbeat. The console gate on
                // the key has already run.
                crate::privacy::set_device_allowed(cfg.privacy_mode_allowed);
                // FR-99 P3 — and the lock-on-end policy: the next session's
                // start reads it. The console gate on the key has already run.
                crate::lock_on_end::set_device_policy(cfg.lock_on_end);
                // FR-164 — and how the console's lock is read, at a set of
                // that key only (`reseed_lock`): every lock reading from here
                // on. The console gate on the key has already run.
                if reseed_lock {
                    crate::lock_state::adopt_from_session(cfg.lock_from_session);
                }
                // FR-164 P2a — and how the lock readings wait, at a set of
                // that key only (`reseed_one_flight`).
                if reseed_one_flight {
                    crate::lock_state::adopt_one_flight(cfg.lock_one_flight);
                }
                // #4853 — and whether a dropped session's lock waits: off takes
                // one that waits now.
                if reseed_grace {
                    crate::lock_on_end::adopt_grace(cfg.lock_on_end_grace);
                }
                // FR-108 — and display match's: the next request reads it.
                // The console gate on the key has already run.
                crate::display_match::set_device_policy(cfg.display_match);
                // FR-101 P2b — and the session-policy floor: the next session
                // is masked by it, and the hub hears it on the next heartbeat.
                crate::session_policy::set_device_policy(crate::session_policy::from_config(&cfg));
                drop(_guard);
                // #3769 — the status answer is recomputed for the same person
                // after the lock, before the answer, so the read right after
                // the set shows it.
                if let Some(files) = files {
                    files.refresh_status().await;
                }
                // The surface says per key whether that re-seed made the
                // change live (FR-84 D2) — log the same truth the client
                // shows, never a blanket "on restart".
                tracing::info!(key = %entry.key, value = ?entry.value,
                    applies = if entry.restart_required { "restart" } else { "live" },
                    "localapi: config key updated");
                // #2092 — a two-row Mac's root half judges the browsers of a
                // row of its own, by its own word: it is asked for the same.
                // Past this daemon's own hold of the one-row lock, which the
                // root half takes for its change.
                if entry.key == "peer_auth" && self.relays_the_root_half() {
                    drop(_permit);
                    let set = peer_auth_set(entry.value.as_deref());
                    match self.root_half.browsers(&set).await {
                        RootReply::Gone => {}
                        RootReply::Answer(answer) => match *answer {
                            Response::ConfigUpdated { entry: theirs } => {
                                for note in theirs.notes {
                                    if !entry.notes.contains(&note) {
                                        entry.notes.push(note);
                                    }
                                }
                            }
                            Response::Error { message } => entry
                                .notes
                                .push(format!("{THE_OTHER_HALF}, and it answered: {message}")),
                            _ => entry.notes.push(format!(
                                "{THE_OTHER_HALF}, and its answer was not one to this change"
                            )),
                        },
                        RootReply::NoAnswer(why) => entry
                            .notes
                            .push(format!("{THE_OTHER_HALF}, and it did not answer ({why})")),
                    }
                }
                Response::ConfigUpdated { entry }
            }
            Err(message) => Response::Error { message },
        }
    }

    /// FR-52 gate 4 — register a password and persist the record.
    ///
    /// Same write discipline as [`config_set`](Self::config_set): the daemon-wide
    /// lock is held across load → derive → save, so a concurrent writer cannot
    /// have its field dropped by our full-struct save, and a failure anywhere
    /// leaves the file untouched (`config::save` is temp + fsync + rename).
    ///
    /// ⚠️ **What is logged here is the whole point of the method's shape**: the
    /// outcome and nothing else. Not the password, not its length, not the
    /// record. The neighbouring `config_set` logs `value = ?entry.value` — which
    /// is right for it and would be a credential in the daemon's rolling log
    /// here, a log `roomler logs` uploads to the server this gate exists to keep
    /// out.
    ///
    /// ⚠️ Deliberately does **not** touch `external_access_enabled`. Setting a
    /// password and opening gate 3 are two decisions; doing the second one on
    /// the operator's behalf would admit outsiders at the moment they were
    /// preparing to.
    ///
    /// Scope of the plaintext, stated because "never leaves the device" invites
    /// a stronger reading than is true: the password exists in the calling CLI's
    /// memory, in this process's memory for the duration of the call (the
    /// request line buffer, serde's scratch, and the argument below), and
    /// nowhere else — no file, no log, no server. It is not zeroized; doing so
    /// for this argument alone while the line buffer in `serve_connection`
    /// holds the same bytes would claim a property the code does not have.
    async fn external_password_set(&self, password: &Secret) -> Response {
        if let Some(refused) = self.root_half_only("the device's external-access password") {
            return refused;
        }
        let Some((path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "config editing is not available on this daemon".into(),
            };
        };
        #[cfg(not(feature = "external-access"))]
        {
            let _ = (path, lock, password);
            // Distinct from "no password is set" on purpose — the fix is a
            // different one (a build/update, not a command), and the two
            // rendering alike is the failure `RpcCap::ExternalAccess` is
            // unconditional to avoid.
            Response::Error {
                message: "this daemon was built without external-access support, so it cannot \
                          hold a password"
                    .into(),
            }
        }
        #[cfg(feature = "external-access")]
        {
            // FR-155 P3b — the one-row lock first.
            let _permit = match self
                .take_for_change("the external-access password was not set")
                .await
            {
                Ok(permit) => permit,
                Err(refused) => return refused,
            };
            let _guard = lock.lock().await;
            let path = path.clone();
            let password = password.expose().to_string();
            // Argon2id by design — hundreds of ms, and this is a blocking KDF,
            // so it must not run on a reactor thread. `spawn_blocking` also
            // keeps the (already blocking) config load/save with it.
            let saved = tokio::task::spawn_blocking(move || {
                let mut cfg =
                    crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
                let (cred, origin) = crate::external_access::set_password(
                    cfg.external_access_setup.as_deref(),
                    &password,
                )
                .map_err(|e| e.to_string())?;
                cfg.external_access_setup = Some(cred.setup);
                cfg.external_access_verifier = Some(cred.verifier);
                crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
                Ok((origin, external_password_state(&cfg)))
            })
            .await
            .unwrap_or_else(|e| Err(format!("external password task join: {e}")));
            match saved {
                Ok((origin, state)) => {
                    tracing::info!(
                        ?origin,
                        gate3_enabled = state.enabled,
                        "localapi: external-access password set"
                    );
                    Response::ExternalPassword(state)
                }
                Err(message) => Response::Error { message },
            }
        }
    }

    /// FR-52 gate 4 — drop the stored record, closing gate 4.
    ///
    /// Ungated by the feature: a device that held a password and was later
    /// downgraded to a build without the credential stack must still be able to
    /// forget it. Clearing is two `None`s and a save — no crypto is involved, so
    /// there is nothing for the feature to gate.
    ///
    /// Both halves go together. A clear that dropped only the verifier would
    /// leave a device that reports "no password set" (correct) next to a stored
    /// setup that a later set would silently reuse — reviving the OPAQUE
    /// identity of a credential the operator believed they had destroyed.
    async fn external_password_clear(&self) -> Response {
        if let Some(refused) = self.root_half_only("the device's external-access password") {
            return refused;
        }
        let Some((path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "config editing is not available on this daemon".into(),
            };
        };
        // FR-155 P3b — the one-row lock first.
        let _permit = match self
            .take_for_change("the external-access password was not cleared")
            .await
        {
            Ok(permit) => permit,
            Err(refused) => return refused,
        };
        let _guard = lock.lock().await;
        let path = path.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let mut cfg =
                crate::config::load(&path).map_err(|e| format!("loading config: {e:#}"))?;
            let had = cfg.external_access_setup.is_some() || cfg.external_access_verifier.is_some();
            cfg.external_access_setup = None;
            cfg.external_access_verifier = None;
            // Saved even when nothing was stored: a half-written pair also
            // reaches here, and an unconditional write is how a clear stays
            // idempotent rather than depending on what it found.
            crate::config::save(&path, &cfg).map_err(|e| format!("saving config: {e:#}"))?;
            Ok((had, external_password_state(&cfg)))
        })
        .await
        .unwrap_or_else(|e| Err(format!("external password task join: {e}")));
        match saved {
            Ok((had, state)) => {
                tracing::info!(had, "localapi: external-access password cleared");
                Response::ExternalPassword(state)
            }
            Err(message) => Response::Error { message },
        }
    }

    /// FR-52 — report gates 3 and 4 as this device sees them.
    ///
    /// Reads the config FILE rather than a boot-time snapshot, for the same
    /// reason [`config_entries`](Self::config_entries) does: an edit made since
    /// startup is exactly what the operator is checking for, and a snapshot
    /// would answer with the state they are trying to change.
    async fn external_password_status(&self) -> Response {
        // FR-43 P3a — the person's file would answer "none set" for a device
        // whose root half may hold one.
        if let Some(refused) = self.root_half_only("the device's external-access password") {
            return refused;
        }
        let Some((path, lock)) = self.config_persist.as_ref() else {
            // No config path: report the build's capability truthfully and the
            // rest as unknown-but-closed. An `Error` here would make "is this
            // supported?" unanswerable, which is the one thing the caller came
            // to ask.
            return Response::ExternalPassword(ExternalPasswordState {
                supported: cfg!(feature = "external-access"),
                ..Default::default()
            });
        };
        let _guard = lock.lock().await;
        let path = path.clone();
        // FR-155 P3b — a read writes nothing, so it takes no one-row lock.
        let loaded = tokio::task::spawn_blocking(move || {
            crate::config::load_without_writing(&path).map_err(|e| format!("loading config: {e:#}"))
        })
        .await
        .unwrap_or_else(|e| Err(format!("config load task join: {e}")));
        match loaded {
            Ok(cfg) => Response::ExternalPassword(external_password_state(&cfg)),
            Err(message) => Response::Error { message },
        }
    }

    /// #2092 — the browsers this device remembers: this daemon's own
    /// ([`own_browsers`]) and, on a Mac, the root half's.
    ///
    /// A Mac may run two services. A one-row Mac's worker holds no enrollment
    /// and so no list: the root half's answer is the answer. A two-row Mac's
    /// per-user half has a row of its own, and the root half another, each
    /// with its own list and its own `peer_auth`: both are asked, and a half
    /// that did not do it is named in `problems`, because a reset that
    /// reached one of two leaves the person locked out of the other.
    async fn trusted_browsers(&self, ask: BrowsersAsk<'_>) -> Response {
        let root = if self.relays_the_root_half() {
            self.root_half.browsers(&ask.request()).await
        } else {
            RootReply::Gone
        };
        if self.no_enrollment {
            return match root {
                RootReply::Answer(answer) => *answer,
                RootReply::Gone | RootReply::NoAnswer(_) => Response::Error {
                    message: "Nothing was read or changed: this Mac's root daemon, which keeps \
                              the list of browsers, did not answer. Try again."
                        .into(),
                },
            };
        }
        let own = self.own_trusted_browsers(ask).await;
        with_the_root_halfs(own, root, ask)
    }

    /// S2 — bounded log tail for the desktop's log viewer. The daemon
    /// resolves the source from ITS OWN perspective (role-correct dirs,
    /// SYSTEM-profile paths the desktop can't even read), caps the
    /// response, and the client polls `size` for follow.
    async fn tail_log(&self, source: &str, max_bytes: Option<u64>) -> Response {
        const CAP_MAX: u64 = 64 * 1024;
        const CAP_DEFAULT: u64 = 32 * 1024;
        let cap = max_bytes.unwrap_or(CAP_DEFAULT).clamp(512, CAP_MAX);
        let source = source.to_string();
        tokio::task::spawn_blocking(move || {
            let Some(path) = crate::logging::tail_source_path(&source) else {
                return Response::Error {
                    message: format!(
                        "no log file for source {source:?} (expected daemon | service | installer | panic)"
                    ),
                };
            };
            match crate::logging::read_tail(&path, cap) {
                Ok((size, content)) => Response::LogTail {
                    path: path.display().to_string(),
                    size,
                    content,
                },
                Err(e) => Response::Error {
                    message: format!("reading {}: {e}", path.display()),
                },
            }
        })
        .await
        .unwrap_or_else(|e| Response::Error {
            message: format!("log tail task join: {e}"),
        })
    }

    #[cfg(feature = "recording")]
    async fn record_start(&self, opts: tunnel_core::localapi::RecordStartOpts) -> Response {
        match &self.recorder {
            Some(r) => r.start(opts).await,
            None => recording_unavailable(),
        }
    }

    #[cfg(feature = "recording")]
    async fn record_stop(&self) -> Response {
        match &self.recorder {
            Some(r) => r.stop().await,
            None => recording_unavailable(),
        }
    }

    #[cfg(feature = "recording")]
    async fn record_status(&self) -> Response {
        match &self.recorder {
            Some(r) => r.status(),
            None => Response::Recording(tunnel_core::localapi::RecordingState::unavailable(
                tunnel_core::localapi::NO_RECORDER,
            )),
        }
    }

    /// FR-92 — keep busy's state, for the tray and `roomler keep-busy`.
    async fn keep_busy_status(&self) -> Response {
        Response::KeepBusy(self.keep_busy_answer(false).await)
    }

    /// FR-92 — the person at the machine stops keep busy. Waits (briefly)
    /// for the engine, so the answer usually already reads "off".
    async fn keep_busy_off(&self) -> Response {
        let info = self.keep_busy_answer(true).await;
        tracing::info!(on = info.on, "localapi: keep busy stopped at this computer");
        Response::KeepBusy(info)
    }

    /// FR-92 P10 — the person at the console turns keep busy on. The
    /// dispatcher has already refused root, services and other sessions —
    /// but not a `roomler exec` on Windows, which runs in the console session
    /// (FR-92 §3g).
    ///
    /// ⚠️ Never relayed to a supervised Mac's GUI worker: the person's own
    /// clients reach the worker's socket directly, and nothing that can only
    /// reach the root daemon may start synthetic input. That daemon's own
    /// engine never runs, so it says where to turn it on instead.
    async fn keep_busy_on(&self, opts: tunnel_core::localapi::KeepBusyStartOpts) -> Response {
        if self.keep_busy_worker.is_some() {
            return Response::Error {
                message: "keep busy runs in this Mac's GUI session: turn it on from the Roomler \
                          menu-bar app, or with `roomler keep-busy on` as yourself"
                    .into(),
            };
        }
        match crate::keep_busy::start_locally_and_wait(&opts, crate::keep_busy::LOCAL_OFF_WAIT)
            .await
        {
            Ok(s) => {
                tracing::info!(
                    on = s.on,
                    reason = s.reason.map(|r| r.wire()).unwrap_or("-"),
                    "localapi: keep busy turned on at this computer"
                );
                Response::KeepBusy(crate::keep_busy::local_info(&s))
            }
            Err(message) => Response::Error { message },
        }
    }

    #[cfg(feature = "recording")]
    async fn recordings_list(&self) -> Response {
        match &self.recorder {
            Some(r) => r.list().await,
            None => recording_unavailable(),
        }
    }

    #[cfg(feature = "recording")]
    async fn recording_delete(&self, name: &str) -> Response {
        match &self.recorder {
            Some(r) => r.delete(name).await,
            None => recording_unavailable(),
        }
    }

    /// FR-84 D3 — "Apply now": restart this daemon through its supervisor.
    ///
    /// LocalAPI-only by construction: no server message reaches this, and
    /// remote configuration never restarts a daemon (docs/remote-config.md
    /// §7b). Refused unless a supervisor was PROVEN at startup, the device
    /// allows it (`local_restart_enabled`, read from the file for this
    /// request), nothing would be lost (a recording), and the last accepted
    /// restart — recorded on disk, so it binds the relaunched process too —
    /// is at least `RESTART_MIN_INTERVAL` old. Under systemd the unit's
    /// effective policy is read back before anything is promised.
    ///
    /// Accepting records the request durably FIRST (a restart that could not
    /// be recorded must not happen — the record is the loop bound), then arms
    /// the exit code and answers. The shutdown itself starts in
    /// [`Self::restart_commit`], after the answer is written.
    async fn restart_daemon(&self, reason: &str) -> Response {
        use crate::supervision as sup;
        let refuse = |message: String| Response::Error { message };
        let Some(restart) = self.restart.as_ref() else {
            return refuse("restarting is not available on this daemon".into());
        };
        let Some((config_path, lock)) = self.config_persist.as_ref() else {
            return refuse("restarting is not available on this daemon (no config)".into());
        };
        let reason = sup::sanitize_reason(reason);
        let inner = &restart.inner;
        let _one_at_a_time = inner.decide.lock().await;

        // The kill switch, from the FILE — the key is live, so an owner's
        // edit is in force for the very next request.
        let enabled = {
            let _guard = lock.lock().await;
            let path = config_path.clone();
            // FR-155 P3b — a read writes nothing, so it takes no one-row lock.
            match tokio::task::spawn_blocking(move || crate::config::load_without_writing(&path))
                .await
            {
                Ok(Ok(cfg)) => cfg.local_restart_enabled,
                Ok(Err(e)) => {
                    return refuse(format!(
                        "could not read local_restart_enabled from {}: {e:#}",
                        config_path.display()
                    ));
                }
                Err(e) => return refuse(format!("config read task: {e}")),
            }
        };
        let record_path = inner.record_path.clone();
        let last =
            match tokio::task::spawn_blocking(move || sup::read_last_request(&record_path)).await {
                Ok(Ok(last)) => last,
                Ok(Err(e)) => {
                    return refuse(format!(
                        "could not read the last restart's record ({e}) — refusing, because that \
                     record is what keeps a restart loop impossible"
                    ));
                }
                Err(e) => return refuse(format!("restart record task: {e}")),
            };
        #[cfg(feature = "recording")]
        let recording = crate::recording::manager::is_recording();
        #[cfg(not(feature = "recording"))]
        let recording = false;
        let now_ms = unix_now_ms();
        let inputs = sup::RestartInputs {
            supervision: inner.supervision,
            enabled,
            last_request_ms: last,
            now_ms,
            uptime: inner.started.elapsed(),
            recording,
            already_accepted: inner.accepted.get().is_some(),
        };
        let supervisor = inner.supervision.wire();
        let refused = |why: String| {
            tracing::info!(%reason, supervisor, refusal = %why, "restart requested through the LocalAPI: refused");
            refuse(why)
        };
        let plan = match sup::decide_restart(&inputs) {
            Ok(plan) => plan,
            Err(why) => return refused(why),
        };
        // #1684 — a systemd unit also tells us how long a stop+relaunch may
        // take (`TimeoutStopSec + RestartSec`), so the caller can wait that
        // long instead of a fixed guess. `None` for every other supervisor and
        // when systemd did not report the timers — the caller keeps its
        // default. Additive on the wire.
        let mut restart_within_s: Option<u64> = None;
        if let sup::Supervision::Systemd(unit) = inner.supervision {
            match sup::confirm_systemd(unit, plan.exit_code).await {
                Ok(within) => restart_within_s = within,
                Err(why) => return refused(why),
            }
        }
        let record = sup::RestartRecord {
            at_ms: now_ms,
            pid: std::process::id(),
            supervisor: plan.supervisor.to_string(),
            reason: reason.clone(),
        };
        let record_path = inner.record_path.clone();
        match tokio::task::spawn_blocking(move || sup::write_record(&record_path, &record)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return refused(format!(
                    "could not record this restart ({e}) — refusing, because that record is \
                     what keeps a restart loop impossible"
                ));
            }
            Err(e) => return refused(format!("restart record task: {e}")),
        }
        // Armed. From here the process WILL restart: `restart_commit` starts
        // the shutdown once this answer is written, and the fallback below
        // covers a connection that never gets that far.
        let _ = inner.accepted.set(plan.exit_code);
        tracing::info!(
            %reason,
            supervisor,
            restart_by = plan.restart_by,
            exit_code = plan.exit_code,
            "restart requested through the LocalAPI: accepted — leaving once the answer is written"
        );
        let fallback = restart.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RESTART_COMMIT_FALLBACK).await;
            fallback.commit();
        });
        Response::DaemonRestarting {
            supervisor: plan.supervisor.to_string(),
            restart_by: plan.restart_by.to_string(),
            exit_code: plan.exit_code,
            pid: std::process::id(),
            started_at_ms: self.started_at_ms,
            restart_within_s,
        }
    }

    /// FR-84 D3 — the `DaemonRestarting` answer is written: start the
    /// graceful shutdown (no-op unless a restart was accepted).
    fn restart_commit(&self) {
        if let Some(restart) = self.restart.as_ref() {
            restart.commit();
        }
    }

    /// Fleet RPC — relay an exec to another device over this daemon's own
    /// agent WS and wait for the answer.
    ///
    /// The daemon is the right actor for three reasons: it already holds an
    /// authenticated server connection (so the CLI needs no credentials of its
    /// own), the server can resolve THIS device's owner as the acting
    /// principal, and the answer arrives asynchronously on the WS receive path
    /// where only the daemon can catch it.
    ///
    /// Note the trust boundary here is deliberately NOT just the pipe ACL,
    /// unlike every other mutating verb: being on this box is not by itself
    /// authority to run commands on a different one. The server applies all
    /// four gates and additionally requires this device to be blessed with
    /// `ExecPolicy::can_originate`.
    async fn exec_remote(
        &self,
        node: &str,
        shell: &str,
        command: &str,
        timeout_ms: u64,
    ) -> Response {
        if let Some(refused) = self.root_half_only("a remote command") {
            return refused;
        }
        let Some(sink) = self.tunnel_hub.sink_now() else {
            return Response::Error {
                message: "not connected to the server — remote commands need the control \
                          connection (check `roomler status`)"
                    .into(),
            };
        };

        let request_id = bson::oid::ObjectId::new().to_hex();
        // Register the waiter BEFORE sending, or a fast answer could arrive
        // with nowhere to go.
        let (_guard, rx) = crate::exec::expect_response(&request_id);

        if sink
            .send(roomler_ai_remote_control::ClientMsg::RpcExecRequest {
                request_id: request_id.clone(),
                target: node.to_string(),
                shell: shell.to_string(),
                command: command.to_string(),
                timeout_ms,
            })
            .await
            .is_err()
        {
            return Response::Error {
                message: "the server connection dropped while sending the command".into(),
            };
        }

        // Our own patience: the command's budget, the server's grace, plus
        // slack for the two extra WS hops this leg adds over the HTTP path.
        let budget = roomler_ai_remote_control::models::exec_limits::clamp_timeout_ms(timeout_ms);
        let deadline = Duration::from_millis(budget) + Duration::from_secs(30);
        let outcome = match tokio::time::timeout(deadline, rx).await {
            Ok(Ok(o)) => o,
            // The waiter was dropped without a value — only happens if the
            // signalling loop tore down mid-flight.
            Ok(Err(_)) => crate::exec::ExecOutcome {
                error: Some("the server connection dropped while awaiting the result".into()),
                ..Default::default()
            },
            Err(_) => crate::exec::ExecOutcome {
                error: Some(format!(
                    "no answer from {node} within {}s",
                    deadline.as_secs()
                )),
                ..Default::default()
            },
        };

        Response::ExecResult {
            request_id,
            node: node.to_string(),
            exit_code: outcome.exit_code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            truncated: outcome.truncated,
            duration_ms: outcome.duration_ms,
            error: outcome.error,
        }
    }

    /// FR-168 — relay `roomler update push` over this device's control WS
    /// and hand the server's answer back, one row a named target.
    ///
    /// As with [`Self::exec_remote`], the pipe ACL is not the boundary: the
    /// LocalAPI admits this verb only on the system socket (`person_may`),
    /// and the server decides the rest against THIS device's owner and its
    /// `cli_origin.update_push`. A push that names this device restarts it,
    /// so its answer may never come; the server pushes it only as a
    /// request's only target.
    async fn update_push(&self, targets: &[String], pin: Option<&str>) -> Response {
        if let Some(refused) = self.root_half_only("an update push") {
            return refused;
        }
        let Some(sink) = self.tunnel_hub.sink_now() else {
            return Response::Error {
                message: "not connected to the server — an update push needs the control \
                          connection (check `roomler status`)"
                    .into(),
            };
        };
        let request_id = bson::oid::ObjectId::new().to_hex();
        // The waiter BEFORE the send, or a fast answer has nowhere to go.
        let (_guard, rx) = crate::update_push::expect_response(&request_id);
        if sink
            .send(roomler_ai_remote_control::ClientMsg::UpdateRequest {
                request_id: request_id.clone(),
                targets: targets.to_vec(),
                pin: pin.map(str::to_string),
            })
            .await
            .is_err()
        {
            return Response::Error {
                message: "the server connection dropped while sending the push".into(),
            };
        }
        // The server reads rows and writes one audit row a target; a minute
        // covers a request of the most targets it admits.
        let deadline = Duration::from_secs(60);
        match tokio::time::timeout(deadline, rx).await {
            Ok(Ok(answer)) => Response::UpdatePush {
                request_id,
                refused: answer.refused,
                reason: answer.reason,
                results: answer
                    .results
                    .into_iter()
                    .map(crate::update_push::row_for_cli)
                    .collect(),
            },
            Ok(Err(_)) => Response::Error {
                message: "the server connection dropped while awaiting the answer".into(),
            },
            // A server older than FR-168 drops the frame it does not know.
            Err(_) => Response::Error {
                message: format!(
                    "no answer from the server within {}s: it may predate `roomler update push`",
                    deadline.as_secs()
                ),
            },
        }
    }

    /// Roomler SSH (P6b) — relay a grant request over this device's control
    /// WS and hand the answer back to the local caller.
    ///
    /// The public key is the CALLER's; the daemon never sees the private half,
    /// so a grant observed anywhere along this path is useless on its own.
    async fn ssh_session(&self, node: &str, public_key: &str, session_secs: u64) -> Response {
        if let Some(refused) = self.root_half_only("an SSH grant") {
            return refused;
        }
        let Some(sink) = self.tunnel_hub.sink_now() else {
            return Response::Error {
                message: "not connected to the server — SSH grants need the control \
                          connection (check `roomler status`)"
                    .into(),
            };
        };

        let request_id = bson::oid::ObjectId::new().to_hex();
        // Register the waiter BEFORE sending, or a fast answer could arrive
        // with nowhere to go.
        let (_guard, rx) = crate::ssh_origin::expect_response(&request_id);

        if sink
            .send(roomler_ai_remote_control::ClientMsg::SshRequest {
                request_id: request_id.clone(),
                target: node.to_string(),
                public_key: public_key.to_string(),
                session_secs,
                // Never a ticket: the field stays parse-only (FR-137 S-B3),
                // and the server refuses a request that carries one.
                ssh_ticket: None,
            })
            .await
            .is_err()
        {
            return Response::Error {
                message: "the server connection dropped while requesting the session".into(),
            };
        }

        // Short on purpose: this is a gate decision plus one push to the
        // target, not a command that runs. A grant also expires in ~60 s, so
        // waiting minutes for one would hand back something already dead.
        let deadline = std::time::Duration::from_secs(30);
        let answer = match tokio::time::timeout(deadline, rx).await {
            Ok(Ok(a)) => a,
            Ok(Err(_)) => crate::ssh_origin::SshGrantAnswer {
                error: Some("the server connection dropped while awaiting the grant".into()),
                ..Default::default()
            },
            Err(_) => crate::ssh_origin::SshGrantAnswer {
                error: Some(format!(
                    "no answer about {node} within {}s",
                    deadline.as_secs()
                )),
                ..Default::default()
            },
        };

        Response::SshSession {
            request_id,
            node: node.to_string(),
            address: answer.address,
            port: answer.port,
            host_pubkey: answer.host_pubkey,
            grant_id: answer.grant_id,
            expires_at_ms: answer.expires_at_ms,
            error: answer.error,
        }
    }

    /// FR-84 D5b — the devices this device may see, asked of the org's
    /// server with the org's agent token (`self_view.rs`). Read-only; the
    /// token never crosses the pipe.
    ///
    /// FR-97 P2g — on a Mac's per-user half, which has no overlay node, the
    /// server's answer is this device alone (`no_node`); the machine's view is
    /// the root half's, asked over its person socket
    /// ([`crate::person_socket::or_machine_view`]).
    async fn devices(&self, org: &str, query: &tunnel_core::localapi::DevicesQuery) -> Response {
        let req = tunnel_core::localapi::Request::Devices {
            org: org.to_string(),
            page: query.page,
            per_page: query.per_page,
            q: query.q.clone(),
            sort: query.sort.clone(),
            dir: query.dir.clone(),
        };
        // FR-43 P3a — on a one-row Mac the worker has no server to ask, and its
        // `self_view` holds the stand-in. The root half's answer is the only one.
        if self.no_enrollment {
            return crate::person_socket::machine_view(req).await;
        }
        let own = match &self.self_view {
            Some(view) => view.devices(org, query).await,
            None => Response::Upstream {
                code: "unsupported".into(),
                message: "this daemon was started without a server identity to ask".into(),
                status: None,
            },
        };
        crate::person_socket::or_machine_view(own, req).await
    }

    /// FR-84 D5b — the mesh graph for the same set (and, FR-97 P2g, the
    /// machine's on a Mac's per-user half, as [`Self::devices`]).
    async fn mesh(&self, org: &str) -> Response {
        let req = tunnel_core::localapi::Request::Mesh {
            org: org.to_string(),
        };
        // FR-43 P3a — as [`Self::devices`].
        if self.no_enrollment {
            return crate::person_socket::machine_view(req).await;
        }
        let own = match &self.self_view {
            Some(view) => view.mesh(org).await,
            None => Response::Upstream {
                code: "unsupported".into(),
                message: "this daemon was started without a server identity to ask".into(),
                status: None,
            },
        };
        crate::person_socket::or_machine_view(own, req).await
    }

    /// FR-97 P2h — on a Mac's per-user half, which runs no overlay node, the
    /// network fields of the status (overlay addresses, exit, MagicDNS) are the
    /// root half's ([`crate::person_socket::or_machine_status`]). Everywhere
    /// else, and on a half with a node of its own, the status is its own.
    ///
    /// FR-43 P3a — on a one-row Mac's worker, so are the identity and the link:
    /// this process holds neither.
    async fn status_view(&self) -> NodeStatus {
        #[cfg(target_os = "macos")]
        {
            crate::person_socket::or_machine_status(self.status(), self.no_enrollment).await
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.status()
        }
    }

    /// FR-97 P2h — and so are its peers, the live links the companion's
    /// Connection column and Overview count read.
    async fn peers_view(&self) -> Vec<PeerInfo> {
        #[cfg(target_os = "macos")]
        {
            // Cloned out first: no borrow of the overlay state across the await.
            let own_ip = self.overlay.borrow().self_ip.clone();
            crate::person_socket::or_machine_peers(self.peers(), own_ip.as_deref()).await
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.peers()
        }
    }

    /// #3864 — on a one-row Mac's worker, the questions its person's app
    /// lists are this process's own and the root half's: the root daemon asks
    /// that Mac's questions on its own broker, and the app reaches this
    /// worker's socket ([`crate::consent_relay::Relay::listed`], over the root
    /// half's person socket). #3967 — on a two-row Mac's per-user half too,
    /// whose root half asks its own row's questions
    /// ([`Self::relays_the_root_half`]). Everywhere else, this daemon's own.
    async fn consent_pending_view(&self) -> Vec<ConsentRequest> {
        let own = self.consent_pending();
        if !self.relays_the_root_half() {
            return own;
        }
        self.root_half.listed(own).await
    }

    /// #3864 — and an answer to a question its own broker is not asking goes
    /// to the root half, whose person socket asks the seat again before it
    /// takes it ([`crate::consent_relay::decided`]). Its own questions, a
    /// malformed id, and every other daemon decide here as before.
    async fn consent_decide_view(&self, session_id: &str, allow: bool) -> Response {
        if !self.relays_the_root_half()
            || !is_hex_object_id(session_id)
            || self.consent.is_asking(session_id)
        {
            return Response::ConsentDecided {
                ok: self.consent_decide(session_id, allow),
            };
        }
        self.root_half.decided(session_id, allow).await
    }

    /// #3967 — a two-row Mac's root half takes its console person's
    /// `consent_relaying` here, for as long as that connection stays open
    /// ([`crate::consent_relay::Announcements`]). Every other daemon refuses
    /// it.
    fn consent_relaying(&self, uid: u32) -> Option<tunnel_core::localapi::HeldForTheConnection> {
        self.announcements.as_ref().map(|book| book.announce(uid))
    }

    /// #3967 — a Mac's per-user half that holds an enrollment, which is a
    /// two-row Mac's, tells its root half it relays (`person_socket::run`). A
    /// one-row Mac's worker does not: its channel says so (`relay-consent`).
    fn announces_consent_relay(&self) -> bool {
        self.macs_per_user_half && !self.no_enrollment
    }

    /// #2871 (review) — is `uid` the person at this device's seat right now
    /// ([`crate::person_socket::at_the_seat_now`])? The person socket asks
    /// before it applies a config change. Only Linux and macOS serve one.
    /// #3796 — on Linux it is asked `files::SEAT_LOOKUP_WAIT` at most, and
    /// may not be known yet.
    async fn at_the_seat_now(&self, uid: u32) -> tunnel_core::localapi::AtTheSeat {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            crate::person_socket::at_the_seat_now(uid).await
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = uid;
            tunnel_core::localapi::AtTheSeat::No
        }
    }

    /// S1b — archive the STALE config copy on a split-config host (the
    /// desktop's "Two configurations found" banner finally gets a button).
    /// The daemon is the only safe actor: it knows which copy it LOADED and
    /// has the rights to touch `%PROGRAMDATA%`. Guards:
    ///   * a second copy must actually exist,
    ///   * the daemon must be connected (proves the live copy's token works),
    ///   * both copies must parse and carry the SAME `agent_id` (a different
    ///     id = a second enrollment — refused, an operator must decide),
    ///   * the stale copy is renamed aside (`config.toml.stale-<ts>`), never
    ///     deleted, its `.prev` with it ([`set_aside`], #4176).
    async fn config_cleanup_stale(&self) -> Response {
        let Some((live_path, lock)) = self.config_persist.as_ref() else {
            return Response::Error {
                message: "config cleanup is not available on this daemon".into(),
            };
        };
        // Candidate copies: the per-user default + (Windows) machine-global.
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(p) = crate::config::default_config_path() {
            candidates.push(p);
        }
        #[cfg(target_os = "windows")]
        candidates.push(crate::config::machine_global_config_path());
        let stale: Vec<_> = candidates
            .into_iter()
            .filter(|p| p != live_path && p.exists())
            .collect();
        let Some(stale_path) = stale.first().cloned() else {
            return Response::ConfigCleaned {
                ok: false,
                detail: "no stale config copy present".into(),
            };
        };
        if !self.connected.load(Ordering::Relaxed) {
            return Response::Error {
                message: "refusing cleanup while disconnected — the live config's \
                          token isn't proven working"
                    .into(),
            };
        }
        let _guard = lock.lock().await;
        // FR-155 P3b — the live file is read, never written, here.
        let live = match crate::config::load_without_writing(live_path) {
            Ok(c) => c,
            Err(e) => {
                return Response::Error {
                    message: format!("live config unreadable: {e:#}"),
                };
            }
        };
        let stale_cfg = match crate::config::load(&stale_path) {
            Ok(c) => c,
            Err(e) => {
                return Response::Error {
                    message: format!("stale config unreadable ({}): {e:#}", stale_path.display()),
                };
            }
        };
        if live.agent_id.is_empty() || live.agent_id != stale_cfg.agent_id {
            return Response::Error {
                message: format!(
                    "refusing cleanup: the copies carry different identities \
                     (live agent_id {} vs {} in {}) — that's a second enrollment, \
                     not a stale duplicate",
                    live.agent_id,
                    stale_cfg.agent_id,
                    stale_path.display()
                ),
            };
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        match set_aside(&stale_path, ts) {
            Ok(archived) => {
                tracing::info!(
                    stale = %stale_path.display(),
                    archived = %archived.display(),
                    "localapi: archived stale config copy"
                );
                Response::ConfigCleaned {
                    ok: true,
                    detail: format!(
                        "archived {} -> {}",
                        stale_path.display(),
                        archived.display()
                    ),
                }
            }
            Err(e) => Response::Error {
                message: format!("archiving {} failed: {e}", stale_path.display()),
            },
        }
    }
}

/// S1b — set the stale config at `stale` aside as `config.toml.stale-<ts>`.
/// #4176 — its last good copy (`.prev`) first, as `config.toml.prev.stale-<ts>`:
/// a start restores a missing config from that copy, so a copy left beside it
/// would bring back the config this sets aside. A copy that cannot be moved
/// moves nothing; with no copy, the config alone.
fn set_aside(stale: &std::path::Path, ts: u64) -> std::io::Result<std::path::PathBuf> {
    let copy = crate::config::prev_path(stale);
    match std::fs::rename(&copy, copy.with_extension(format!("prev.stale-{ts}"))) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let archived = stale.with_extension(format!("toml.stale-{ts}"));
    std::fs::rename(stale, &archived)?;
    Ok(archived)
}

/// #4367 — how one org's peers are listed, decided from that org's own control
/// socket and its overlay runtime: live while both are up; kept and marked
/// while the socket is down and the runtime still runs (the runtime outlives
/// the socket, and its carriers keep running through the outage); none when the
/// org ended (disabled, or its loop stopped for good) or its runtime is gone,
/// the socket up or down (#4461), since a view keeps its last list after that.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Listing {
    Live,
    Kept(ControlDown),
    Nothing,
}

impl Listing {
    /// `lost_at_ms` is read AFTER `connected` (see `ConnectedGuard`'s drop);
    /// `runtime_alive` is not asked for an org that ended.
    fn of(
        connected: bool,
        lost_at_ms: u64,
        ended: bool,
        runtime_alive: impl FnOnce() -> bool,
    ) -> Self {
        if (!connected && ended) || !runtime_alive() {
            Self::Nothing
        } else if connected {
            Self::Live
        } else {
            Self::Kept(ControlDown {
                since_ms: (lost_at_ms != 0).then_some(lost_at_ms),
            })
        }
    }

    /// One org's view, listed as this says.
    fn apply(self, mut peers: Vec<PeerInfo>) -> Vec<PeerInfo> {
        match self {
            Self::Live => {}
            Self::Kept(mark) => {
                for p in &mut peers {
                    p.control_down = Some(mark);
                }
            }
            Self::Nothing => peers.clear(),
        }
        peers
    }
}

/// #4367 — what `peers()` needs from one [`OrgRuntime`] row, copied out so
/// that no lock is held while the views are read.
struct OrgGate {
    label: String,
    primary: bool,
    tenant_id: String,
    connected: Arc<AtomicBool>,
    lost_at_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Disabled, or its loop stopped for good (`terminal_error`): the org's
    /// server said a final goodbye (the device was removed there, or a policy
    /// refused it), a duplicate-instance stop, or a config that failed to load.
    ended: bool,
}

impl OrgGate {
    fn of(row: &OrgRuntime) -> Self {
        let ended = !row.enabled
            || row
                .terminal_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
        Self {
            label: row.label.clone(),
            primary: row.primary,
            tenant_id: row.tenant_id.clone(),
            connected: row.connected.clone(),
            lost_at_ms: row.control_lost_at_ms.clone(),
            ended,
        }
    }

    fn listing(&self, runtime_alive: &RuntimeAlive) -> Listing {
        let connected = self.connected.load(Ordering::Acquire);
        Listing::of(
            connected,
            self.lost_at_ms.load(Ordering::Relaxed),
            self.ended,
            || runtime_alive(&self.tenant_id),
        )
    }
}

/// Overlay [`ConnectionType::Tunnel`] onto every peer whose WG carrier is down
/// (`Blocked`/`Offline`) but whose backing `agent_id` is in `tunneled` — the set
/// of agent ids reached by a live daemon tunnel flow (P3b-3). Pure so the
/// precedence (Direct > Relay > **Tunnel** > Blocked > Offline — Tunnel never
/// masks a live WG carrier) is unit-tested without a hub. No-op on empty
/// `tunneled`.
fn apply_tunnel_override(peers: &mut [PeerInfo], tunneled: &HashSet<String>) {
    if tunneled.is_empty() {
        return;
    }
    for p in peers.iter_mut() {
        let gap = matches!(
            p.connection,
            ConnectionType::Blocked | ConnectionType::Offline
        );
        if gap && p.agent_id.as_deref().is_some_and(|a| tunneled.contains(a)) {
            p.connection = ConnectionType::Tunnel;
        }
    }
}

/// Spawn the RTT prober (P3b-3): every [`RTT_PROBE_INTERVAL`], ICMP-ping each
/// carrier-reachable peer with `pinger` and cache the round-trip so `peers()`
/// can surface `rtt_ms`. The daemon spawns it on every node, with its one
/// pinger (the netstack's, else [`OsPinger`], P8-cosmetics); a peer that has
/// not answered yet has no `rtt_ms`.
///
/// Probes **only** `Direct`/`Relay` peers — a `Blocked`/`Offline` peer has no
/// working carrier, so a ping just burns the full timeout and would stretch the
/// sequential cycle. Pings sequentially so a burst of ICMP never hits the wire
/// at once; the worst-case cycle is (live-peer-count × [`RTT_PROBE_TIMEOUT`]),
/// comfortably under the interval for realistic meshes. Exits on `shutdown`.
pub fn spawn_rtt_prober(
    pinger: Arc<dyn NetstackPinger>,
    overlay: watch::Receiver<OverlayView>,
    cache: RttCache,
    mut shutdown: watch::Receiver<bool>,
    on_sample: Option<RttSampleHook>,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RTT_PROBE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return; }
                }
                _ = tick.tick() => {}
            }
            // Snapshot the peers to probe, then release the watch borrow before
            // any await (the borrow is not held across the ping).
            let targets: Vec<(String, String, IpAddr)> = overlay
                .borrow()
                .peers
                .iter()
                .filter(|p| matches!(p.connection, ConnectionType::Direct | ConnectionType::Relay))
                .filter_map(|p| {
                    let ip = p.overlay_ip.as_deref()?;
                    ip.parse::<IpAddr>()
                        .ok()
                        .map(|addr| (p.node_id.clone(), ip.to_string(), addr))
                })
                .collect();
            for (node_id, key, ip) in targets {
                if let Ok(rtt) = pinger.ping(ip, RTT_PROBE_TIMEOUT).await {
                    let ms = rtt.as_millis().min(u32::MAX as u128) as u32;
                    if let Ok(mut c) = cache.lock() {
                        c.insert(key, (ms, Instant::now()));
                    }
                    // B1 — hand the sample to the overlay runtime's quality
                    // plane (a timeout deliberately hands over NOTHING —
                    // loss is the death path's business).
                    if let Some(hook) = &on_sample {
                        hook(&node_id, ms);
                    }
                }
            }
        }
    });
}

/// B1 — optional per-sample prober callback: `(node_id_hex, rtt_ms)` for
/// every SUCCESSFUL probe. Feature-agnostic — the overlay-enabled caller
/// (app.rs) bridges it into the runtime's `OverlayEvent` channel via a
/// weak sender, so this module never grows an overlay-feature dependency.
pub type RttSampleHook = Arc<dyn Fn(&str, u32) + Send + Sync>;

/// A 24-char hex ObjectId — the only shape a session id may take before it's
/// used as a sentinel filename. Guards [`DaemonState::consent_decide`] against a
/// caller smuggling path separators / traversal into the filename.
/// FR-52 — build the device's gate-3 / gate-4 view from its config.
///
/// ⚠️ `password_set` requires **both** halves. A config holding one without the
/// other authenticates nobody, so reporting it as "set" would tell an operator
/// their device is ready when the next connection attempt will fail to parse the
/// record — and the fix for both states is the same command, so there is nothing
/// lost by calling the broken one "not set".
///
/// ⚠️ `supported` is `cfg!`, not a runtime probe: it answers "was this binary
/// built with the credential stack", which is the question whose fix is a
/// different build rather than a different command.
fn external_password_state(cfg: &crate::config::AgentConfig) -> ExternalPasswordState {
    ExternalPasswordState {
        supported: cfg!(feature = "external-access"),
        password_set: cfg.external_access_setup.is_some() && cfg.external_access_verifier.is_some(),
        enabled: cfg.external_access_enabled,
        consent_mode: cfg.external_consent_mode.clone(),
        max_permissions: cfg.external_max_permissions.clone(),
    }
}

/// #2092 — the enrollments whose lists of browsers this daemon keeps, by
/// tenant id, each with its label where there is more than one to tell apart.
/// A disabled one too: its list is still there when it is enabled again.
fn enrollments(cfg: &crate::config::AgentConfig) -> Vec<(String, Option<String>)> {
    let many = !cfg.orgs.is_empty();
    let primary = many.then(|| crate::config::PRIMARY_ORG_LABEL.to_string());
    let mut all = vec![(cfg.tenant_id.clone(), primary)];
    all.extend(
        cfg.orgs
            .iter()
            .map(|o| (o.tenant_id.clone(), Some(o.label.clone()))),
    );
    all.retain(|(tenant, _)| !tenant.is_empty());
    all
}

/// #2092 — `cfg`'s lists of browsers, after `ask` was done to them. Blocking.
/// An enrollment whose file fails is named in `problems` and the others are
/// done all the same.
fn own_browsers(
    path: &std::path::Path,
    cfg: &crate::config::AgentConfig,
    ask: BrowsersAsk<'_>,
) -> TrustedBrowsersInfo {
    use crate::peer_auth;
    let mut info = TrustedBrowsersInfo {
        policy: crate::config_surface::entry_for(cfg, "peer_auth")
            .and_then(|e| e.value)
            .unwrap_or_default(),
        ..Default::default()
    };
    let mut removed = match ask {
        BrowsersAsk::List | BrowsersAsk::Trust { .. } => None,
        BrowsersAsk::Remove { .. } | BrowsersAsk::Reset => Some(0),
    };
    let mut added = matches!(ask, BrowsersAsk::Trust { .. }).then_some(0u32);
    for (tenant, label) in enrollments(cfg) {
        let problem = |what: &str, why: String| match &label {
            Some(label) => {
                format!("The list of browsers of the organization {label} {what}: {why}")
            }
            None => format!("The list of browsers {what}: {why}"),
        };
        let gone = match ask {
            BrowsersAsk::List => Ok(Some(0)),
            BrowsersAsk::Remove { key } => peer_auth::remove(path, &tenant, key).map(Some),
            BrowsersAsk::Trust { key } => peer_auth::trust(path, &tenant, key).map(|new| {
                let new = u32::try_from(new).unwrap_or(u32::MAX);
                added = added.map(|all| all.saturating_add(new));
                None
            }),
            BrowsersAsk::Reset => peer_auth::reset(path, &tenant),
        };
        match gone {
            Ok(gone) => {
                removed = removed
                    .zip(gone)
                    .map(|(all, gone)| all + u32::try_from(gone).unwrap_or(u32::MAX));
            }
            Err(why) => info.problems.push(problem("was not changed", why)),
        }
        match peer_auth::browsers(path, &tenant) {
            Ok(browsers) => {
                info.browsers
                    .extend(browsers.into_iter().map(|b| TrustedBrowser {
                        fingerprint: fingerprint(&b.key),
                        key: b.key,
                        org: label.clone(),
                        user_id: b.user_id,
                        person: b.person,
                        browser: b.browser,
                        first_seen: b.first_seen,
                        last_used: b.last_used,
                    }));
            }
            Err(why) => info.problems.push(problem("could not be read", why)),
        }
        let refused = peer_auth::refused(path, &tenant).into_iter();
        info.refused.extend(refused.map(|r| RefusedBrowser {
            fingerprint: fingerprint(&r.key),
            key: r.key,
            org: label.clone(),
            user_id: r.user_id,
            person: r.person,
            browser: r.browser,
            at: r.at,
        }));
    }
    info.removed = removed;
    info.added = added;
    if cfg.peer_auth == PeerAuthPolicy::Enforce {
        info.notes = if info.browsers.is_empty() {
            vec![NOBODY_ON_THE_LIST.into()]
        } else {
            // A list that cannot be read is said above, in `problems`.
            enforce_notes(path, cfg).unwrap_or_default()
        };
    }
    info
}

const NOBODY_ON_THE_LIST: &str = "This device refuses every session: it lets in only the browsers \
                                  on its list, and there is none on it. Trust one it refused, or \
                                  reset the list.";

fn fingerprint(key: &str) -> String {
    roomler_ai_remote_control::signaling::peer_auth_fingerprint(key).unwrap_or_default()
}

/// #2092 — may `cfg`'s device refuse the browsers it does not know, and what
/// should the person who asks for that know? An error, in words, when it would
/// refuse everyone: no list has a browser on it, or one cannot be read. A
/// disabled organization is left out: nobody opens a session through it.
/// Blocking.
fn enforce_notes(
    path: &std::path::Path,
    cfg: &crate::config::AgentConfig,
) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let mut known = std::collections::HashSet::new();
    for (tenant, label) in enrollments(cfg) {
        let disabled = cfg.orgs.iter().any(|o| o.tenant_id == tenant && !o.enabled);
        if disabled {
            continue;
        }
        let list = crate::peer_auth::browsers(path, &tenant)
            .map_err(|why| format!("the list of browsers could not be read ({why})"))?;
        if let (true, Some(label)) = (list.is_empty(), &label) {
            notes.push(format!(
                "No browser of the organization {label} is on the list, so each of its sessions \
                 is refused until you trust one."
            ));
        }
        known.extend(list.into_iter().map(|b| b.key));
    }
    match known.len() {
        0 => {
            return Err(
                "no browser is on this device's list, so it would refuse every session. Connect \
                 once from each browser you want to keep, then turn it on"
                    .into(),
            );
        }
        1 => notes.push(
            "Only one browser is on the list. If you lose it, or clear its site data, somebody \
             has to be at this device, or run a command on it, to let another in."
                .into(),
        ),
        _ => {}
    }
    let others: Vec<&str> = [
        (cfg.exec_enabled, "remote commands (exec_enabled)"),
        (cfg.ssh_enabled, "Roomler SSH (ssh_enabled)"),
        (
            cfg.remote_config_enabled,
            "settings from the organization (remote_config_enabled)",
        ),
    ]
    .into_iter()
    .filter_map(|(on, what)| on.then_some(what))
    .collect();
    if !others.is_empty() {
        notes.push(format!(
            "Only remote desktop sessions ask for a browser on the list. Also on here, and not \
             asking for one: {}.",
            others.join(", ")
        ));
    }
    Ok(notes)
}

/// #2092 — the answers of a two-row Mac's two halves as one. A browser both
/// know is one row: a remove takes it off both. `half` starts a sentence about
/// the root half. A `peer_auth` that differs is said with the list alone:
/// `problems` after a change is what the change did not reach.
fn both_halves(
    own: Response,
    theirs: TrustedBrowsersInfo,
    half: &str,
    ask: BrowsersAsk<'_>,
) -> Response {
    let mut info = match own {
        Response::TrustedBrowsers(info) => info,
        // This half failed: what the other did, with this one's words.
        other => {
            let mut info = theirs;
            if let Response::Error { message } = other {
                info.problems.push(message);
            }
            return Response::TrustedBrowsers(info);
        }
    };
    if ask == BrowsersAsk::List && theirs.policy != info.policy {
        info.problems.push(format!(
            "{half}, and its `peer_auth` is `{}`",
            theirs.policy
        ));
    }
    info.added = info
        .added
        .zip(theirs.added)
        .map(|(a, b)| a.saturating_add(b));
    for browser in theirs.refused {
        if !info
            .refused
            .iter()
            .any(|b| b.key == browser.key && b.user_id == browser.user_id)
        {
            info.refused.push(browser);
        }
    }
    for note in theirs.notes {
        if !info.notes.contains(&note) {
            info.notes.push(note);
        }
    }
    info.removed = info
        .removed
        .zip(theirs.removed)
        .map(|(a, b)| a.saturating_add(b));
    for browser in theirs.browsers {
        if !info
            .browsers
            .iter()
            .any(|b| b.key == browser.key && b.user_id == browser.user_id)
        {
            info.browsers.push(browser);
        }
    }
    info.problems.extend(theirs.problems);
    Response::TrustedBrowsers(info)
}

/// How a sentence about a two-row Mac's root half starts.
const THE_OTHER_HALF: &str = "This Mac also runs a system service with a list of its own";

/// #2092 — the set of `peer_auth` asked of a Mac's root half.
fn peer_auth_set(value: Option<&str>) -> Request {
    Request::ConfigSet {
        key: "peer_auth".into(),
        value: value.map(str::to_string),
    }
}

/// #2092 — `own`, with what came of the same ask at a two-row Mac's root half.
/// No root half changes nothing. One that refused, or did not answer, is said
/// in `problems`: it may be stopped, and still has its list
/// ([`crate::consent_relay::Relay::browsers`]).
fn with_the_root_halfs(own: Response, root: RootReply, ask: BrowsersAsk<'_>) -> Response {
    const HALF: &str = THE_OTHER_HALF;
    let problem = match root {
        RootReply::Gone => return own,
        RootReply::Answer(answer) => match *answer {
            Response::TrustedBrowsers(theirs) => return both_halves(own, theirs, HALF, ask),
            Response::Error { message } if tunnel_core::localapi::is_unknown_verb(&message) => {
                format!("{HALF}, and it is older than this command")
            }
            Response::Error { message } => format!("{HALF}, and it answered: {message}"),
            _ => format!("{HALF}, and its answer was not one to this question"),
        },
        RootReply::NoAnswer(why) => format!("{HALF}, and it did not answer ({why})"),
    };
    match own {
        Response::TrustedBrowsers(mut info) => {
            info.problems.push(problem);
            Response::TrustedBrowsers(info)
        }
        other => other,
    }
}

/// A 24-hex ObjectId: the only shape a consent question's id takes. FR-149 —
/// the session panel's ask and the worker's gate check it too.
pub(crate) fn is_hex_object_id(s: &str) -> bool {
    s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl OrgRuntime {
    /// The row of a secondary's loop that starts now, on the handles of `ctx`,
    /// or of an entry that runs none.
    pub fn secondary(org: &crate::config::OrgEntry, ctx: &crate::signaling::OrgCtx) -> Self {
        Self {
            label: org.label.clone(),
            server_url: org.server_url.clone(),
            tenant_id: org.tenant_id.clone(),
            agent_id: org.agent_id.clone(),
            primary: false,
            enabled: org.enabled,
            connected: Arc::new(AtomicBool::new(false)),
            terminal_error: Arc::new(Mutex::new(None)),
            updates_ignored: ctx.updates_ignored.clone(),
            overlay_mode: org.overlay_mode.wire(),
            token: ctx.token.clone(),
            control_lost_at_ms: ctx.control_lost_at_ms.clone(),
            credentials: ctx.rekey.status(),
        }
    }
}

/// #5343 — puts `row` in the place of the org's row (by its label), or at the
/// end: the start of an org's loop, whose handles the row holds.
pub fn replace_org(registry: &OrgStatusRegistry, row: OrgRuntime) {
    let mut rows = registry.lock().unwrap_or_else(|e| e.into_inner());
    match rows.iter_mut().find(|r| r.label == row.label) {
        Some(old) => *old = row,
        None => rows.push(row),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tunnel_core::localapi::ConnectionType;

    /// #4176 — the cleanup sets the stale config's last good copy (`.prev`)
    /// aside with it, the copy first: a start restores a missing config from
    /// its copy, and a copy left behind would bring back the config the
    /// cleanup set aside. A copy that cannot be set aside moves nothing.
    #[test]
    fn the_cleanup_sets_the_last_good_copy_aside_with_the_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stale = dir.path().join("config.toml");
        let copy = dir.path().join("config.toml.prev");
        std::fs::write(&stale, "config").expect("the config");
        std::fs::write(&copy, "copy").expect("its copy");
        let archived = set_aside(&stale, 7).expect("set aside");
        assert_eq!(archived, dir.path().join("config.toml.stale-7"));
        assert!(!stale.exists() && !copy.exists(), "both set aside");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml.prev.stale-7")).ok(),
            Some("copy".to_string())
        );

        // No copy: the config alone.
        std::fs::write(&stale, "config").expect("the config");
        assert_eq!(
            set_aside(&stale, 8).expect("set aside"),
            dir.path().join("config.toml.stale-8")
        );
        assert!(!stale.exists());

        // A copy that cannot take its new name: nothing moves.
        std::fs::write(&stale, "config").expect("the config");
        std::fs::write(&copy, "copy").expect("its copy");
        let taken = dir.path().join("config.toml.prev.stale-9");
        std::fs::create_dir(&taken).expect("a folder in the way");
        std::fs::write(taken.join("x"), "x").expect("not empty");
        assert!(set_aside(&stale, 9).is_err());
        assert!(stale.exists() && copy.exists(), "nothing moved");
    }

    /// P8-cosmetics — the locale-tolerant ping-output parse: English, German,
    /// sub-millisecond, and Linux fractional forms all yield the right integer;
    /// output without a real measurement yields None.
    #[test]
    fn parse_ping_ms_is_locale_tolerant() {
        assert_eq!(
            parse_ping_ms("Reply from 100.64.0.1: bytes=32 time=4ms TTL=128"),
            Some(4)
        );
        assert_eq!(
            parse_ping_ms("Antwort von 100.64.0.1: Bytes=32 Zeit=101ms TTL=128"),
            Some(101)
        );
        assert_eq!(
            parse_ping_ms("Reply from 100.64.0.1: bytes=32 time<1ms TTL=128"),
            Some(1)
        );
        assert_eq!(
            parse_ping_ms("64 bytes from 100.64.0.14: icmp_seq=1 ttl=64 time=0.523 ms"),
            Some(0)
        );
        assert_eq!(parse_ping_ms("Request timed out."), None);
        assert_eq!(parse_ping_ms("streams and other ms-free words"), None);
    }

    fn view() -> OverlayView {
        OverlayView {
            self_ip: Some("100.64.0.2".into()),
            self_ip6: Some("fd72:6f6f:6d6c::6440:2".into()),
            peers: vec![PeerInfo {
                node_id: "n2".into(),
                name: "peer".into(),
                org: String::new(),
                overlay_ip: Some("100.64.0.1".into()),
                overlay_ip6: Some("fd72:6f6f:6d6c::6440:1".into()),
                online: true,
                connection: ConnectionType::Relay,
                upgrading: false,
                stalled: false,
                rtt_ms: None,
                last_seen_ms: None,
                agent_id: None,
                relay_local: Some("94.130.141.74:10850".into()),
                relay_dst: Some("5.9.157.226:12728".into()),
                relay_kind: None,
                relay_transport: None,
                relay_server: None,
                why: None,
                probes: Vec::new(),
                debug: None,
                control_down: None,
            }],
            exit_node: None,
            route_offer_withheld: None,
            route_offered_late: None,
            host_firewall: None,
            dns: None,
            derp_inbound_drops: None,
            srflx: None,
            warm_relay: None,
            direct_socks: Vec::new(),
        }
    }

    fn consent_broker(tag: &str) -> crate::consent::ConsentBroker {
        crate::consent::ConsentBroker::new(
            crate::consent::Mode::AutoGrant,
            std::env::temp_dir().join(format!("roomler-las-consent-{tag}-{}", std::process::id())),
        )
        .unwrap()
    }

    fn empty_rtt_cache() -> RttCache {
        Arc::new(Mutex::new(HashMap::new()))
    }

    /// `status` always names the account, and names the real one. Before
    /// this, `roomler status` printed "service (SYSTEM)" for every daemon: a
    /// per-user Fedora install read as a system one (FR-93's lab, 0.4.128).
    /// The test process is the daemon's stand-in: unprivileged in CI's lib
    /// lane, root under its sudo step.
    #[tokio::test]
    async fn status_names_the_account_the_daemon_runs_as() {
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("privileged"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        let s = st.status();
        #[cfg(unix)]
        // SAFETY: `geteuid` reads the caller's own credentials; it cannot fail.
        let expected = unsafe { libc::geteuid() == 0 };
        #[cfg(windows)]
        let expected = crate::win_identity::process_is_local_system();
        assert_eq!(s.privileged, Some(expected));
        // The kind of node does not follow the account.
        assert_eq!(s.mode, DaemonMode::Service);
    }

    /// #2551 — `status` survives the overlay runtime publishing its view
    /// while it reads. tokio's watch lock parks a new reader once a writer
    /// waits, so a `status` that took the view's read lock twice deadlocked
    /// when a publish landed between the two: it waited on the writer, the
    /// writer waited on its first guard, and every later borrow, the
    /// heartbeat's included, waited on both (`signaling=95s@heartbeat.sys`,
    /// 0.4.177). A writer spinning on `send_replace` keeps that window
    /// covered, so a deadlocking `status` fails here at the timeout; the
    /// old one failed every run.
    #[tokio::test]
    async fn status_survives_a_view_publish_mid_read() {
        let (tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("view-publish"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    tx.send_replace(view());
                }
            })
        };
        // `status` starts the process-wide netstate monitor on its first
        // call, which spawns a task: the reader needs the test's runtime.
        let rt = tokio::runtime::Handle::current();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let _rt = rt.enter();
            for _ in 0..20_000 {
                assert_eq!(st.status().overlay_ip.as_deref(), Some("100.64.0.2"));
            }
            let _ = done_tx.send(());
        });
        let outcome = done_rx.recv_timeout(Duration::from_secs(30));
        stop.store(true, Ordering::Relaxed);
        // A deadlocked reader never reports and its writer never returns, so
        // neither is joined. A reader that panicked fails with its own panic.
        assert!(
            !matches!(outcome, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            "status() deadlocked against the overlay view's writer (#2551)"
        );
        writer.join().unwrap();
        if let Err(panic) = reader.join() {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn resolve_targets_and_ping_without_pinger_errors() {
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("ping"),
            None, // no pinger: a state no daemon builds
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        // Resolve by peer name (from `view`), by first label, and by literal IP.
        assert_eq!(
            st.resolve_overlay("peer", false),
            Some(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)))
        );
        assert_eq!(
            st.resolve_overlay("PEER.myorg.roomler.net", false),
            Some(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)))
        );
        assert_eq!(
            st.resolve_overlay("100.64.0.9", false),
            Some(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)))
        );
        // prefer_v6 picks the runtime-published derived v6 for a NAME target…
        assert_eq!(
            st.resolve_overlay("peer", true),
            Some("fd72:6f6f:6d6c::6440:1".parse().unwrap())
        );
        // …and a literal v6 target is accepted as-is.
        assert_eq!(
            st.resolve_overlay("fd72:6f6f:6d6c::6440:9", false),
            Some("fd72:6f6f:6d6c::6440:9".parse().unwrap())
        );
        assert_eq!(st.resolve_overlay("ghost", false), None);
        // With no pinger (a test's state only) `ping` is a clean Error, not a Pong.
        assert!(matches!(
            st.ping("peer", 0, false).await,
            Response::Error { .. }
        ));
    }

    #[test]
    fn consent_pending_scan_is_bounded() {
        let (_tx, rx) = watch::channel(view());
        let broker = consent_broker("cap");
        let dir = broker.sentinel_dir().unwrap().to_path_buf();
        // Stuff the dir well past the cap with well-formed pending sentinels
        // (only the daemon writes here in production — this simulates a
        // corrupted / adversarially stuffed directory).
        for i in 0..80u32 {
            let req = tunnel_core::localapi::ConsentRequest {
                session_id: format!("{i:024x}"),
                controller_name: "x".into(),
                permissions: "VIEW_SCREEN".into(),
                timeout_secs: 30,
                kind: "rc".into(),
                detail: String::new(),
                expires_at_ms: 0,
                surface: String::new(),
                org: String::new(),
            };
            std::fs::write(
                dir.join(format!("{i:024x}.pending")),
                serde_json::to_string(&req).unwrap(),
            )
            .unwrap();
        }
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            broker,
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        let pending = st.consent_pending();
        assert!(
            pending.len() <= 64,
            "consent_pending scan must be capped at 64, got {}",
            pending.len()
        );
        assert!(
            pending.len() >= 60,
            "the cap should still return a full page, got {}",
            pending.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #3939 — with no data folder the daemon's broker has no folder of its
    /// own, and its file channel is off: an approval left in a file where a
    /// stand-in folder used to be is never taken. The LocalAPI, which the
    /// tray and `roomlerd consent` reach the daemon through, still lists each
    /// question and decides it, an approval and a denial alike.
    #[tokio::test]
    async fn with_the_file_channel_off_the_localapi_lists_and_decides() {
        use crate::consent::{
            ConsentBroker, Decision, Mode, PendingPrompt, PromptKind, PromptSurface,
        };
        let window = Duration::from_secs(30);
        let mode = Mode::Prompt { timeout: window };
        let broker =
            ConsentBroker::on_own_folder(mode, Err(anyhow::anyhow!("no data folder in this test")));
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            broker.clone(),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        let temp = std::env::temp_dir();
        for (session, allow, decided) in [
            ("393900000000000000000b01", true, Decision::Granted),
            ("393900000000000000000b02", false, Decision::Denied),
        ] {
            let asking = broker.request_with_mode(session, mode);
            let question = PendingPrompt {
                kind: PromptKind::RemoteControl,
                asked_by: "tester",
                permissions: "VIEW".into(),
                detail: String::new(),
                org: String::new(),
                timeout: window,
                surface: PromptSurface::Companion,
            };
            broker
                .write_prompt(session, &question)
                .expect("the question is marked");
            let left = [temp.join("roomlerd-consent"), temp.clone()]
                .map(|dir| dir.join(format!("{session}.approve")));
            for file in &left {
                let _ = std::fs::create_dir_all(file.parent().unwrap());
                std::fs::write(file, "0\n").unwrap();
            }
            let listed = st.consent_pending().iter().any(|q| q.session_id == session);
            let taken = st.consent_decide(session, allow);
            let decision = tokio::time::timeout(Duration::from_secs(3), asking).await;
            let still_listed = st.consent_pending().iter().any(|q| q.session_id == session);
            for file in &left {
                let _ = std::fs::remove_file(file);
            }
            assert!(listed, "{session}: the LocalAPI did not list the question");
            assert!(taken, "{session}: the LocalAPI's answer was refused");
            assert_eq!(
                decision.expect("an answered question resolves promptly"),
                decided,
                "{session}"
            );
            assert!(
                !still_listed,
                "{session}: a decided question is still listed"
            );
        }
    }

    /// #3864 — a one-row Mac, stood in. The root half: the root daemon's
    /// state behind its person socket, served for `person` as that socket
    /// serves (`Scope::Person`), with `person` at the seat (a Mac's look at
    /// `/dev/console`). Everything but the seat is the root daemon's own.
    struct SeatedRoot {
        root: DaemonState,
        person: u32,
    }

    #[async_trait]
    impl LocalApiState for SeatedRoot {
        fn status(&self) -> NodeStatus {
            self.root.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            self.root.peers()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            self.root.flows()
        }
        fn consent_pending(&self) -> Vec<ConsentRequest> {
            self.root.consent_pending()
        }
        fn consent_decide(&self, session_id: &str, allow: bool) -> bool {
            self.root.consent_decide(session_id, allow)
        }
        async fn consent_pending_view(&self) -> Vec<ConsentRequest> {
            self.root.consent_pending_view().await
        }
        async fn consent_decide_view(&self, session_id: &str, allow: bool) -> Response {
            self.root.consent_decide_view(session_id, allow).await
        }
        async fn at_the_seat_now(&self, uid: u32) -> tunnel_core::localapi::AtTheSeat {
            if uid == self.person {
                tunnel_core::localapi::AtTheSeat::Yes
            } else {
                tunnel_core::localapi::AtTheSeat::No
            }
        }
    }

    /// One request over a connection `state` serves for `peer` under `scope`,
    /// as the LocalAPI listeners serve it, and its answer.
    async fn round_trip(
        state: Arc<dyn LocalApiState>,
        peer: tunnel_core::localapi::ClientPeer,
        scope: tunnel_core::localapi::Scope,
        req: &tunnel_core::localapi::Request,
    ) -> Option<Response> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client, server) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(async move {
            tunnel_core::localapi::serve_connection_scoped(server, &*state, peer, scope).await
        });
        let (rd, mut wr) = tokio::io::split(client);
        let mut line = serde_json::to_string(req).ok()?;
        line.push('\n');
        wr.write_all(line.as_bytes()).await.ok()?;
        let mut lines = tokio::io::BufReader::new(rd).lines();
        let answer = lines.next_line().await.ok()??;
        drop(wr);
        drop(lines);
        let _ = served.await;
        serde_json::from_str(&answer).ok()
    }

    /// The worker's road to the root half, stood in: the root daemon's
    /// person socket for `person`, asked as the worker asks it, as `person`.
    struct ServedRootHalf {
        root: Arc<SeatedRoot>,
    }

    #[async_trait]
    impl crate::consent_relay::RootHalf for ServedRootHalf {
        async fn ask(
            &self,
            req: &tunnel_core::localapi::Request,
        ) -> crate::consent_relay::RootReply {
            let person = self.root.person;
            let peer = tunnel_core::localapi::ClientPeer {
                uid: Some(person),
                gid: Some(20),
                ..tunnel_core::localapi::ClientPeer::UNKNOWN
            };
            let scope = tunnel_core::localapi::Scope::Person { owner_uid: person };
            match round_trip(self.root.clone(), peer, scope, req).await {
                Some(answer) => crate::consent_relay::RootReply::Answer(Box::new(answer)),
                None => crate::consent_relay::RootReply::NoAnswer(
                    "the connection ended with no answer".into(),
                ),
            }
        }
    }

    /// The person's app, as the worker's own endpoint admits it: on Unix its
    /// own account (the socket is 0600 and theirs); on Windows, where a peer
    /// has no uid, an elevated caller, which every OS admits there.
    fn the_app() -> tunnel_core::localapi::ClientPeer {
        #[cfg(unix)]
        {
            tunnel_core::localapi::ClientPeer {
                // SAFETY: geteuid never fails.
                uid: Some(unsafe { libc::geteuid() }),
                ..tunnel_core::localapi::ClientPeer::UNKNOWN
            }
        }
        #[cfg(not(unix))]
        {
            tunnel_core::localapi::ClientPeer {
                elevated: Some(true),
                ..tunnel_core::localapi::ClientPeer::UNKNOWN
            }
        }
    }

    /// What the app hears from the worker's own endpoint for `req`.
    async fn the_app_asks(
        worker: &Arc<DaemonState>,
        req: tunnel_core::localapi::Request,
    ) -> Response {
        round_trip(
            worker.clone(),
            the_app(),
            tunnel_core::localapi::Scope::Full,
            &req,
        )
        .await
        .expect("the worker answers")
    }

    /// The questions the app lists, by id.
    async fn listed_to_the_app(worker: &Arc<DaemonState>) -> Vec<String> {
        match the_app_asks(worker, tunnel_core::localapi::Request::ConsentPending).await {
            Response::ConsentPending(list) => list.into_iter().map(|q| q.session_id).collect(),
            other => panic!("a list, not {other:?}"),
        }
    }

    /// A daemon's state over `broker`, as each half of a one-row Mac builds
    /// it.
    fn half(broker: crate::consent::ConsentBroker) -> DaemonState {
        let (_tx, rx) = watch::channel(view());
        DaemonState::new(
            String::new(),
            "mac".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            broker,
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
    }

    /// #5132 — the question as `self-update` asks it, over the daemon's own dispatcher, to
    /// a daemon's own state: the release that waits, the one held back after it, not the
    /// record that is over with the first, and that the machine's own record is closed to
    /// this daemon as well.
    #[tokio::test]
    async fn a_person_is_told_what_this_daemon_does_not_install() {
        use crate::held_release::Store;
        use crate::update_holds::tests::{Asks, Here, failed_twice};
        let dir = tempfile::tempdir().expect("a folder");
        let store = Store::beside_a_closed_one(dir.path());
        failed_twice(&store, &["99.0.1", "99.0.2"]);
        let _here = Here::waits_for("99.0.1", store);
        let _asks = Asks::of(Arc::new(half(consent_broker("holds"))));
        let told = crate::update_holds::ask_the_service().await.expect("told");
        assert_eq!(told.running, env!("CARGO_PKG_VERSION"));
        let holds: Vec<_> = told
            .holds
            .iter()
            .map(|h| (h.version.as_str(), h.state.as_str(), h.file.as_str()))
            .collect();
        assert_eq!(
            holds,
            [
                ("99.0.1", "waits_for_restart", "held"),
                ("99.0.2", "held_back", "")
            ]
        );
        assert!(told.closed, "{told:?}");
        // An account that reads all there is says nothing of that.
        let store = Store::at(dir.path());
        Store::set_for_test(Some(store));
        let told = crate::update_holds::ask_the_service().await.expect("told");
        assert!(!told.closed, "{told:?}");
    }

    /// FR-151 D1 — `live_work` counts this daemon's own sessions and answers
    /// the age of the newest ask it recorded: none recorded, no age; one that
    /// reads as made later than now (the clock went back), no age either.
    #[test]
    fn live_work_counts_the_registry_and_the_ask() {
        let sessions = crate::rc_sessions::RcSessionRegistry::new();
        let (kill, _orders) = tokio::sync::mpsc::channel(1);
        sessions.insert(
            bson::oid::ObjectId::new(),
            "viewer".into(),
            "VIEW".into(),
            String::new(),
            kill,
        );
        let book = Arc::new(crate::updater::AskBook::default());
        let st = half(consent_broker("fr151-d1"))
            .with_rc_sessions(sessions)
            .with_ask_book(book.clone());
        let before = st.live_work().expect("the daemon reports live work");
        assert_eq!(before.rc_sessions, 1);
        assert_eq!(before.ask_age_secs, None);
        let now = std::time::SystemTime::now();
        book.record_at(
            crate::updater::AskedBy::Operator { pin: None },
            now - std::time::Duration::from_secs(30),
        );
        let after = st.live_work().expect("live work");
        assert!(matches!(after.ask_age_secs, Some(30..=32)), "{after:?}");
        book.record_at(
            crate::updater::AskedBy::Person,
            now + std::time::Duration::from_secs(600),
        );
        assert_eq!(st.live_work().expect("live work").ask_age_secs, None);
    }

    /// FR-151 D2 — a daemon that runs as root records no person's ask, so a
    /// root daemon's record is only ever an operator's push; a person's own
    /// daemon records it, and answers its age.
    #[test]
    fn a_root_daemon_records_no_persons_ask() {
        let book = Arc::new(crate::updater::AskBook::default());
        let root = half(consent_broker("fr151-d2r"))
            .with_ask_book(book.clone())
            .with_privileged(true);
        assert!(root.ask_for_update().is_err());
        assert_eq!(book.newest(), None, "nothing recorded");
        let person = half(consent_broker("fr151-d2p"))
            .with_ask_book(book.clone())
            .with_privileged(false);
        assert_eq!(person.ask_for_update(), Ok(()));
        assert_eq!(
            book.newest().map(|ask| ask.by),
            Some(crate::updater::AskedBy::Person)
        );
        let age = person.live_work().expect("live work").ask_age_secs;
        assert!(matches!(age, Some(0..=2)), "{age:?}");
    }
    /// A question the companion is to show, on `broker`.
    pub(crate) fn ask_on(
        broker: &crate::consent::ConsentBroker,
        id: &str,
        window: Duration,
    ) -> impl std::future::Future<Output = crate::consent::Decision> + Send + use<> {
        let asking = broker.request_with_mode(id, crate::consent::Mode::Prompt { timeout: window });
        let question = crate::consent::PendingPrompt {
            kind: crate::consent::PromptKind::RemoteControl,
            asked_by: "viewer 2",
            permissions: "VIEW|INPUT".into(),
            detail: String::new(),
            org: String::new(),
            timeout: window,
            surface: crate::consent::PromptSurface::Companion,
        };
        broker
            .write_prompt(id, &question)
            .expect("the question is marked");
        asking
    }

    /// A one-row Mac's two halves, each with a broker over a folder of its
    /// own, as the root daemon's is in root's home and the worker's in the
    /// person's: the root half behind its person socket for `person`, and the
    /// worker, with no enrollment unless `enrolled`, asking that socket.
    pub(crate) fn one_row_mac(
        dirs: &tempfile::TempDir,
        window: Duration,
        enrolled: bool,
    ) -> (
        crate::consent::ConsentBroker,
        crate::consent::ConsentBroker,
        Arc<DaemonState>,
    ) {
        let mode = crate::consent::Mode::Prompt { timeout: window };
        let root_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("root")).unwrap();
        let worker_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("person")).unwrap();
        let root = Arc::new(SeatedRoot {
            root: half(root_broker.clone()),
            person: 501,
        });
        let worker = half(worker_broker.clone())
            .with_no_enrollment(!enrolled)
            .with_root_half(Arc::new(ServedRootHalf { root }));
        (root_broker, worker_broker, Arc::new(worker))
    }

    /// #3864 — on a one-row Mac the app reaches the worker's socket, and a
    /// question the ROOT half asks (the one its native panel could not show)
    /// is listed there and answered from there: an approval and a denial each
    /// reach the root half's broker, which decides, and the question is then
    /// listed no more. Nothing is written anywhere but each half's own
    /// folder.
    ///
    /// Red before #3864: the worker listed only its own broker's questions, so
    /// the app had nothing to show, and its answer reached a broker that was
    /// not asking.
    #[tokio::test]
    async fn a_one_row_workers_app_lists_and_decides_the_root_halfs_questions() {
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, _worker_broker, worker) = one_row_mac(&dirs, window, false);
        for (id, allow, decided) in [
            (
                "386400000000000000000a01",
                true,
                crate::consent::Decision::Granted,
            ),
            (
                "386400000000000000000a02",
                false,
                crate::consent::Decision::Denied,
            ),
        ] {
            let asking = ask_on(&root_broker, id, window);
            assert!(
                listed_to_the_app(&worker).await.iter().any(|q| q == id),
                "{id}: the root half's question is not listed to the app"
            );
            let answer = the_app_asks(
                &worker,
                tunnel_core::localapi::Request::ConsentDecide {
                    session_id: id.into(),
                    allow,
                },
            )
            .await;
            assert_eq!(answer, Response::ConsentDecided { ok: true }, "{id}");
            let decision = tokio::time::timeout(Duration::from_secs(3), asking)
                .await
                .expect("an answered question ends promptly");
            assert_eq!(decision, decided, "{id}");
            assert!(
                !listed_to_the_app(&worker).await.iter().any(|q| q == id),
                "{id}: a decided question is still listed"
            );
        }
    }

    /// FR-149 AC2 (D3) — a click on the screen worker's panel takes the
    /// app's road: on a root daemon's question it goes to the root half,
    /// whose person socket asks the seat again before its broker takes it
    /// (`consent_decide_view`'s rule); on the worker's own question it stays
    /// with the worker's broker; and after a question's window it is
    /// refused. The click goes as the worker's signalling loop sends it: by
    /// the road `consent_relay::panel_road` chooses (the registered road, or
    /// the worker's own broker when it asks the question), through
    /// `panel_answered`.
    ///
    /// Review F1 — a click the root half did not take tells the root daemon,
    /// unasked, that the panel no longer shows the question (`not_up`,
    /// `CLICK_NOT_TAKEN`); a click that was taken, or that the worker's own
    /// broker decided, tells it nothing.
    ///
    /// Red before FR-149: the panel's click went to the worker's own broker
    /// alone, which refused the root daemon's question as one it was not
    /// asking. Red before the review's F1: a refused click told nobody.
    #[tokio::test]
    async fn a_session_panel_click_on_the_roots_question_takes_the_apps_road() {
        use crate::indicator::session_panel::{CLICK_NOT_TAKEN, PanelState};
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, worker_broker, worker) = one_row_mac(&dirs, window, false);
        async fn decided(
            asking: impl std::future::Future<Output = crate::consent::Decision>,
        ) -> crate::consent::Decision {
            tokio::time::timeout(Duration::from_secs(3), asking)
                .await
                .expect("a question ends promptly")
        }
        /// A click on the worker's panel, and what the root daemon was told.
        async fn click(
            own: &crate::consent::ConsentBroker,
            id: &str,
            allow: bool,
        ) -> (bool, Vec<PanelState>) {
            let road = crate::consent_relay::panel_road(own, id);
            let mut said = Vec::new();
            let taken =
                crate::consent_relay::panel_answered(own, road.as_deref(), id, allow, |state| {
                    said.push(state);
                    true
                })
                .await;
            (taken, said)
        }

        crate::consent_relay::road_for_tests::with_the_road(worker.clone(), async {
            // The root daemon's question, shown on the worker's panel.
            let roots = "414900000000000000000b01";
            let asking = ask_on(&root_broker, roots, window);
            let (taken, said) = click(&worker_broker, roots, true).await;
            assert!(taken, "the click on the root daemon's question was refused");
            assert_eq!(said, Vec::new(), "a click that was taken");
            assert_eq!(decided(asking).await, crate::consent::Decision::Granted);

            // The worker's own question stays with the worker's broker.
            let own = "414900000000000000000b02";
            let asking = ask_on(&worker_broker, own, window);
            assert!(crate::consent_relay::panel_road(&worker_broker, own).is_none());
            let (taken, said) = click(&worker_broker, own, false).await;
            assert!(taken);
            assert_eq!(said, Vec::new(), "the worker's own question");
            assert_eq!(decided(asking).await, crate::consent::Decision::Denied);

            // After the window, a click counts for nothing, and the root
            // daemon hears that the panel no longer shows the question.
            let late = "414900000000000000000b03";
            let asking = ask_on(&root_broker, late, Duration::from_millis(300));
            assert_eq!(decided(asking).await, crate::consent::Decision::Timeout);
            let (taken, said) = click(&worker_broker, late, true).await;
            assert!(!taken, "a click after the window was taken");
            assert_eq!(
                said,
                vec![PanelState::NotUp {
                    why: CLICK_NOT_TAKEN.into()
                }],
                "the root daemon was not told that the panel no longer shows its question"
            );
        })
        .await;
    }

    /// #3967 — a question `broker` asks of the companion, of `kind`: the root
    /// half's exec or SSH question, or the per-user half's own.
    fn ask_kind_on(
        broker: &crate::consent::ConsentBroker,
        id: &str,
        window: Duration,
        kind: crate::consent::PromptKind,
    ) -> impl std::future::Future<Output = crate::consent::Decision> + Send + use<> {
        let asking = broker.request_with_mode(id, crate::consent::Mode::Prompt { timeout: window });
        let question = crate::consent::PendingPrompt {
            kind,
            asked_by: "viewer 2",
            permissions: String::new(),
            detail: "uptime".into(),
            org: String::new(),
            timeout: window,
            surface: crate::consent::PromptSurface::Companion,
        };
        broker
            .write_prompt(id, &question)
            .expect("the question is marked");
        asking
    }

    /// #3967 — the root half's person sockets as a Mac serves them: one, for
    /// the person at the console (`root.person`). Asked as `uid`, the way that
    /// account's per-user half asks it (`machine_answer`): for any other
    /// account there is no socket at its path, and the listener drops a
    /// connection from anyone but its person (`localapi::person_peer_ok`).
    struct PersonSocketFor {
        root: Arc<SeatedRoot>,
        uid: u32,
    }

    #[async_trait]
    impl crate::consent_relay::RootHalf for PersonSocketFor {
        async fn ask(
            &self,
            req: &tunnel_core::localapi::Request,
        ) -> crate::consent_relay::RootReply {
            if self.uid != self.root.person {
                return crate::consent_relay::RootReply::Gone;
            }
            let served = ServedRootHalf {
                root: self.root.clone(),
            };
            crate::consent_relay::RootHalf::ask(&served, req).await
        }
    }

    /// #3967 — a two-row Mac's halves, each with a broker over a folder of
    /// its own: the root half behind its person socket for the person at the
    /// console (uid 501), asking its own row's questions, and that person's
    /// per-user half, which holds an enrollment, asks its own row's, and
    /// lists the root half's over that socket.
    fn two_row_mac(
        dirs: &tempfile::TempDir,
        window: Duration,
    ) -> (
        crate::consent::ConsentBroker,
        crate::consent::ConsentBroker,
        Arc<SeatedRoot>,
        Arc<DaemonState>,
    ) {
        let mode = crate::consent::Mode::Prompt { timeout: window };
        let root_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("root")).unwrap();
        let own_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("person")).unwrap();
        let root = Arc::new(SeatedRoot {
            root: half(root_broker.clone()),
            person: 501,
        });
        let per_user = half(own_broker.clone())
            .with_macs_per_user_half(true)
            .with_root_half(Arc::new(PersonSocketFor {
                root: root.clone(),
                uid: 501,
            }));
        (root_broker, own_broker, root, Arc::new(per_user))
    }

    /// #3967 — on a two-row Mac the app reaches the per-user half's socket,
    /// and a question the ROOT half asks for its own row (an exec or SSH
    /// question, which its native panel could not show while it showed
    /// another) is listed there and answered from there: an approval and a
    /// denial each reach the root half's broker, which decides, and the
    /// question is then listed no more.
    ///
    /// Red before #3967: the per-user half listed only its own broker's
    /// questions, so the app had nothing to show, and its answer reached a
    /// broker that was not asking.
    #[tokio::test]
    async fn a_two_row_per_user_halfs_app_lists_and_decides_the_root_halfs_questions() {
        use crate::consent::{Decision, PromptKind};
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, _own_broker, _root, per_user) = two_row_mac(&dirs, window);
        for (id, kind, allow, decided) in [
            (
                "396700000000000000000a01",
                PromptKind::Exec,
                true,
                Decision::Granted,
            ),
            (
                "396700000000000000000a02",
                PromptKind::Ssh,
                false,
                Decision::Denied,
            ),
        ] {
            let asking = ask_kind_on(&root_broker, id, window, kind);
            assert!(
                listed_to_the_app(&per_user).await.iter().any(|q| q == id),
                "{id}: the root half's question is not listed to the app"
            );
            let answer = the_app_asks(
                &per_user,
                tunnel_core::localapi::Request::ConsentDecide {
                    session_id: id.into(),
                    allow,
                },
            )
            .await;
            assert_eq!(answer, Response::ConsentDecided { ok: true }, "{id}");
            let decision = tokio::time::timeout(Duration::from_secs(3), asking)
                .await
                .expect("an answered question ends promptly");
            assert_eq!(decision, decided, "{id}");
            assert!(
                !listed_to_the_app(&per_user).await.iter().any(|q| q == id),
                "{id}: a decided question is still listed"
            );
        }
    }

    /// #3967, the control — the per-user half's OWN questions (its own row's
    /// screen) are listed and decided by its own broker, as before #3967,
    /// while the root half asks one of its own beside them: the answer to the
    /// per-user half's question reaches the per-user half's broker, and the
    /// root half's question still asks.
    #[tokio::test]
    async fn a_two_row_per_user_halfs_own_questions_stay_its_own_brokers() {
        use crate::consent::{Decision, PromptKind};
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, own_broker, _root, per_user) = two_row_mac(&dirs, window);
        let own = "396700000000000000000b01";
        let theirs = "396700000000000000000b02";
        let own_asking = ask_on(&own_broker, own, window);
        let _root_asking = ask_kind_on(&root_broker, theirs, window, PromptKind::Exec);
        assert!(
            listed_to_the_app(&per_user).await.iter().any(|q| q == own),
            "the per-user half's own question is listed"
        );
        let answer = the_app_asks(
            &per_user,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: own.into(),
                allow: true,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: true });
        let decided = tokio::time::timeout(Duration::from_secs(3), own_asking)
            .await
            .expect("the per-user half's own question ends");
        assert_eq!(decided, Decision::Granted);
        assert!(
            root_broker.is_asking(theirs),
            "the root half's question still asks"
        );
        assert!(
            !root_broker.is_asking(own),
            "the root half's broker never held it"
        );
    }

    /// #3967, the owner's note 2 — both halves ask at once: the per-user
    /// half a remote-control question for its own row (under the server's
    /// session id), the root half an SSH question for its row (under an id it
    /// minted). The app lists both, once each; an answer to the per-user
    /// half's reaches the per-user half's broker and leaves the root half's
    /// asking; an answer to the root half's reaches the root half's broker.
    /// An id neither asks is refused, by the root half, and decides nothing.
    ///
    /// Red before #3967: the root half's question was never listed.
    #[tokio::test]
    async fn a_two_row_macs_halves_each_take_the_answers_to_their_own() {
        use crate::consent::{Decision, PromptKind};
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, own_broker, _root, per_user) = two_row_mac(&dirs, window);
        let own = bson::oid::ObjectId::new().to_hex();
        let theirs = bson::oid::ObjectId::new().to_hex();
        let own_asking = ask_on(&own_broker, &own, window);
        let root_asking = ask_kind_on(&root_broker, &theirs, window, PromptKind::Ssh);
        let mut listed = listed_to_the_app(&per_user).await;
        listed.sort();
        let mut both = vec![own.clone(), theirs.clone()];
        both.sort();
        assert_eq!(listed, both, "both, once each");

        let answer = the_app_asks(
            &per_user,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: own.clone(),
                allow: false,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: true });
        let decided = tokio::time::timeout(Duration::from_secs(3), own_asking)
            .await
            .expect("the per-user half's own question ends");
        assert_eq!(decided, Decision::Denied);
        assert!(
            root_broker.is_asking(&theirs),
            "the root half's question still asks"
        );
        assert!(
            !root_broker.is_asking(&own) && !own_broker.is_asking(&theirs),
            "neither broker ever held the other's question"
        );

        let answer = the_app_asks(
            &per_user,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: theirs.clone(),
                allow: true,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: true });
        let decided = tokio::time::timeout(Duration::from_secs(3), root_asking)
            .await
            .expect("the root half's question ends");
        assert_eq!(decided, Decision::Granted);

        let nobodys = bson::oid::ObjectId::new().to_hex();
        let answer = the_app_asks(
            &per_user,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: nobodys,
                allow: true,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: false });
        assert!(listed_to_the_app(&per_user).await.is_empty());
    }

    /// #3967 — the root half's questions reach the console person's per-user
    /// half alone. Another account's per-user half (signed in, but not at the
    /// screen) asks the root half's person socket for its own uid, which the
    /// root half does not serve: its app lists only that half's own
    /// questions, and an answer from it to the root half's question is
    /// refused and decides nothing. The console person's app, beside it,
    /// lists the root half's question.
    #[tokio::test]
    async fn another_accounts_per_user_half_gets_no_root_questions() {
        use crate::consent::PromptKind;
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, _own_broker, root, console_half) = two_row_mac(&dirs, window);
        let mode = crate::consent::Mode::Prompt { timeout: window };
        let bobs_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("bob")).unwrap();
        let bobs_half = Arc::new(
            half(bobs_broker.clone())
                .with_macs_per_user_half(true)
                .with_root_half(Arc::new(PersonSocketFor { root, uid: 502 })),
        );
        let theirs = "396700000000000000000c01";
        let bobs_own = "396700000000000000000c02";
        let _root_asking = ask_kind_on(&root_broker, theirs, window, PromptKind::Exec);
        let _bobs_asking = ask_on(&bobs_broker, bobs_own, window);

        assert_eq!(
            listed_to_the_app(&bobs_half).await,
            [bobs_own],
            "another account's app lists only its own half's questions"
        );
        let answer = the_app_asks(
            &bobs_half,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: theirs.into(),
                allow: true,
            },
        )
        .await;
        assert_eq!(
            answer,
            Response::Error {
                message: crate::consent_relay::NO_ANSWER_FROM_THE_ROOT.into()
            }
        );
        assert!(
            root_broker.is_asking(theirs),
            "the root half's question still asks"
        );
        assert!(
            listed_to_the_app(&console_half)
                .await
                .iter()
                .any(|q| q == theirs),
            "the console person's app lists it"
        );
    }

    /// #3864, the owner's question 4 — each half keeps its own questions. The
    /// worker's broker asks one too (a recording's question, under an id it
    /// mints), and the root half asks another: the app lists both, once
    /// each; an answer to the worker's own reaches the worker's broker and
    /// leaves the root half's question asking; an answer to the root half's
    /// reaches the root half's broker. An id neither asks is refused, by the
    /// root half, and decides nothing.
    ///
    /// Red before #3864: the root half's question was never listed.
    #[tokio::test]
    async fn the_worker_and_the_root_half_each_take_the_answers_to_their_own() {
        use crate::consent::Decision;
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let (root_broker, worker_broker, worker) = one_row_mac(&dirs, window, false);
        // Ids as each daemon makes them: an ObjectId the worker minted for its
        // own question, and the server's session id for the root half's.
        let own = bson::oid::ObjectId::new().to_hex();
        let theirs = bson::oid::ObjectId::new().to_hex();
        let own_asking = ask_on(&worker_broker, &own, window);
        let root_asking = ask_on(&root_broker, &theirs, window);
        let mut listed = listed_to_the_app(&worker).await;
        listed.sort();
        let mut both = vec![own.clone(), theirs.clone()];
        both.sort();
        assert_eq!(listed, both, "both, once each");

        let answer = the_app_asks(
            &worker,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: own.clone(),
                allow: false,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: true });
        let decided = tokio::time::timeout(Duration::from_secs(3), own_asking)
            .await
            .expect("the worker's own question ends");
        assert_eq!(decided, Decision::Denied);
        assert!(
            root_broker.is_asking(&theirs),
            "the root half's question still asks"
        );
        assert!(
            !root_broker.is_asking(&own) && !worker_broker.is_asking(&theirs),
            "neither broker ever held the other's question"
        );

        let answer = the_app_asks(
            &worker,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: theirs.clone(),
                allow: true,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: true });
        let decided = tokio::time::timeout(Duration::from_secs(3), root_asking)
            .await
            .expect("the root half's question ends");
        assert_eq!(decided, Decision::Granted);

        let nobodys = bson::oid::ObjectId::new().to_hex();
        let answer = the_app_asks(
            &worker,
            tunnel_core::localapi::Request::ConsentDecide {
                session_id: nobodys,
                allow: true,
            },
        )
        .await;
        assert_eq!(answer, Response::ConsentDecided { ok: false });
        assert!(listed_to_the_app(&worker).await.is_empty());
    }

    /// The root half gone or stalled, stood in: it never answers, or has
    /// nothing at all to say.
    struct StalledRootHalf {
        gone: bool,
    }

    #[async_trait]
    impl crate::consent_relay::RootHalf for StalledRootHalf {
        async fn ask(
            &self,
            _req: &tunnel_core::localapi::Request,
        ) -> crate::consent_relay::RootReply {
            if self.gone {
                return crate::consent_relay::RootReply::Gone;
            }
            std::future::pending().await
        }
    }

    /// #3864, the owner's question 5 — the relay is bounded. With the root
    /// half's socket gone, or the root half stalled, the app still hears the
    /// worker's own list, within [`crate::consent_relay::RELAY_WITHIN`].
    #[tokio::test(start_paused = true)]
    async fn a_gone_or_stalled_root_half_leaves_the_workers_own_list_in_time() {
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let mode = crate::consent::Mode::Prompt { timeout: window };
        let broker = crate::consent::ConsentBroker::new(mode, dirs.path().join("person")).unwrap();
        let own = "386400000000000000000c01";
        let _asking = ask_on(&broker, own, window);
        for gone in [true, false] {
            let worker = Arc::new(
                half(broker.clone())
                    .with_no_enrollment(true)
                    .with_root_half(Arc::new(StalledRootHalf { gone })),
            );
            let asked = tokio::time::Instant::now();
            assert_eq!(listed_to_the_app(&worker).await, [own], "gone: {gone}");
            let waited = asked.elapsed();
            assert!(
                waited <= crate::consent_relay::RELAY_WITHIN + Duration::from_millis(50),
                "gone: {gone}: the app waited {waited:?}"
            );
        }
    }

    /// #3967, the owner's question 5 — the relay is bounded on a two-row Mac
    /// too. With the root half's socket gone, or the root half stalled, the
    /// app still hears the per-user half's own list within
    /// [`crate::consent_relay::RELAY_WITHIN`], and an answer to a question
    /// that is not the per-user half's is refused within
    /// [`crate::consent_relay::DECIDE_WITHIN`], in words that say to try
    /// again.
    ///
    /// Red before #3967: the per-user half sent no answer to the root half,
    /// and its own broker refused it at once as one it was not asking.
    #[tokio::test(start_paused = true)]
    async fn a_gone_or_stalled_root_half_leaves_the_per_user_halfs_own_list_and_answer_in_time() {
        use crate::consent_relay::{DECIDE_WITHIN, NO_ANSWER_FROM_THE_ROOT, RELAY_WITHIN};
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let mode = crate::consent::Mode::Prompt { timeout: window };
        let broker = crate::consent::ConsentBroker::new(mode, dirs.path().join("person")).unwrap();
        let own = "396700000000000000000d01";
        let theirs = "396700000000000000000d02";
        let _asking = ask_on(&broker, own, window);
        for gone in [true, false] {
            let per_user = Arc::new(
                half(broker.clone())
                    .with_macs_per_user_half(true)
                    .with_root_half(Arc::new(StalledRootHalf { gone })),
            );
            let asked = tokio::time::Instant::now();
            assert_eq!(listed_to_the_app(&per_user).await, [own], "gone: {gone}");
            let waited = asked.elapsed();
            assert!(
                waited <= RELAY_WITHIN + Duration::from_millis(50),
                "gone: {gone}: the list waited {waited:?}"
            );
            let asked = tokio::time::Instant::now();
            let answer = the_app_asks(
                &per_user,
                tunnel_core::localapi::Request::ConsentDecide {
                    session_id: theirs.into(),
                    allow: true,
                },
            )
            .await;
            assert_eq!(
                answer,
                Response::Error {
                    message: NO_ANSWER_FROM_THE_ROOT.into()
                },
                "gone: {gone}"
            );
            let waited = asked.elapsed();
            assert!(
                waited <= DECIDE_WITHIN + Duration::from_millis(50),
                "gone: {gone}: the answer waited {waited:?}"
            );
        }
    }

    /// #4011 — the root half's road, stood in so that it can miss a list or
    /// be gone: while `misses`, a list asked of it never answers (a root half
    /// slow for that poll); while `gone`, no socket is at its path. Otherwise
    /// it is the root half's person socket, as [`ServedRootHalf`] asks it.
    struct Unsteady {
        root: Arc<SeatedRoot>,
        misses: AtomicBool,
        gone: AtomicBool,
    }

    #[async_trait]
    impl crate::consent_relay::RootHalf for Unsteady {
        async fn ask(
            &self,
            req: &tunnel_core::localapi::Request,
        ) -> crate::consent_relay::RootReply {
            use std::sync::atomic::Ordering::SeqCst;
            if self.gone.load(SeqCst) {
                return crate::consent_relay::RootReply::Gone;
            }
            if self.misses.load(SeqCst)
                && matches!(req, tunnel_core::localapi::Request::ConsentPending)
            {
                return std::future::pending().await;
            }
            let served = ServedRootHalf {
                root: self.root.clone(),
            };
            crate::consent_relay::RootHalf::ask(&served, req).await
        }
    }

    /// #4011 — on a one-row Mac's worker and on a two-row Mac's per-user
    /// half, a root half that misses one list between two answers leaves its
    /// question on the list the app reads, after the process's own, at every
    /// step. So the companion's prompt for it neither comes down for that
    /// poll nor comes back placed anew, with its click hold armed again. The
    /// miss costs the relay's own bound, no more. A root half that is gone
    /// takes its question off at once.
    ///
    /// Red before #4011: the missed list held the process's own question
    /// alone.
    #[tokio::test(start_paused = true)]
    async fn a_root_half_that_misses_one_list_leaves_its_question_on_the_apps_list() {
        use crate::consent_relay::RELAY_WITHIN;
        use std::sync::atomic::Ordering::SeqCst;
        let window = Duration::from_secs(30);
        let dirs = tempfile::tempdir().unwrap();
        let mode = crate::consent::Mode::Prompt { timeout: window };
        let root_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("root")).unwrap();
        let own_broker =
            crate::consent::ConsentBroker::new(mode, dirs.path().join("person")).unwrap();
        let root = Arc::new(SeatedRoot {
            root: half(root_broker.clone()),
            person: 501,
        });
        let own = "401100000000000000000a01";
        let theirs = "401100000000000000000a02";
        let _own_asking = ask_on(&own_broker, own, window);
        let _root_asking = ask_kind_on(
            &root_broker,
            theirs,
            window,
            crate::consent::PromptKind::Exec,
        );
        for one_row in [true, false] {
            let road = Arc::new(Unsteady {
                root: root.clone(),
                misses: AtomicBool::new(false),
                gone: AtomicBool::new(false),
            });
            let process = if one_row {
                half(own_broker.clone()).with_no_enrollment(true)
            } else {
                half(own_broker.clone()).with_macs_per_user_half(true)
            };
            let process = Arc::new(process.with_root_half(road.clone()));
            let shape = if one_row { "one row" } else { "two rows" };

            assert_eq!(
                listed_to_the_app(&process).await,
                [own, theirs],
                "{shape}: an answer"
            );
            road.misses.store(true, SeqCst);
            let asked = tokio::time::Instant::now();
            assert_eq!(
                listed_to_the_app(&process).await,
                [own, theirs],
                "{shape}: a missed list"
            );
            let waited = asked.elapsed();
            assert!(
                waited <= RELAY_WITHIN + Duration::from_millis(50),
                "{shape}: the missed list waited {waited:?}"
            );
            road.misses.store(false, SeqCst);
            assert_eq!(
                listed_to_the_app(&process).await,
                [own, theirs],
                "{shape}: an answer again"
            );

            road.gone.store(true, SeqCst);
            let asked = tokio::time::Instant::now();
            assert_eq!(
                listed_to_the_app(&process).await,
                [own],
                "{shape}: the root half is gone"
            );
            assert_eq!(asked.elapsed(), Duration::ZERO, "{shape}: at once");
        }
    }

    /// #3967 — which daemon tells a root half that it lists the root half's
    /// questions: a Mac's per-user half that holds an enrollment, which is a
    /// two-row Mac's (the LaunchAgent's, or the supervised worker's). Not a
    /// one-row Mac's worker, whose channel says it (`relay-consent`), and not
    /// a root half, nor any daemon on Linux or Windows.
    ///
    /// Red before #3967: no daemon said so.
    #[test]
    fn only_a_two_row_macs_per_user_half_tells_its_root_half() {
        let broker = consent_broker("tells");
        assert!(
            half(broker.clone())
                .with_macs_per_user_half(true)
                .announces_consent_relay(),
            "a two-row Mac's per-user half"
        );
        assert!(
            !half(broker.clone())
                .with_macs_per_user_half(true)
                .with_no_enrollment(true)
                .announces_consent_relay(),
            "a one-row Mac's worker"
        );
        assert!(
            !half(broker).announces_consent_relay(),
            "a root half, a Linux or a Windows daemon"
        );
    }

    /// #3967 — a two-row Mac's root half takes its console person's
    /// announcement over the person socket, for as long as that connection
    /// stays open, and reads it at every prompt: from that person only, not
    /// from root. A daemon that is no Mac's root half refuses it.
    ///
    /// Red before #3967: the person socket refused it.
    #[tokio::test]
    async fn a_two_row_root_half_takes_its_persons_announcement_while_the_connection_is_open() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let book = Arc::new(crate::consent_relay::Announcements::default());
        let root: Arc<dyn LocalApiState> =
            Arc::new(half(consent_broker("takes")).with_announcements(book.clone()));
        let person = tunnel_core::localapi::ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..tunnel_core::localapi::ClientPeer::UNKNOWN
        };
        let scope = tunnel_core::localapi::Scope::Person { owner_uid: 501 };
        let say = tunnel_core::localapi::Request::ConsentRelaying;

        let (client, server) = tokio::io::duplex(4096);
        let served = tokio::spawn({
            let root = root.clone();
            let person = person.clone();
            async move {
                tunnel_core::localapi::serve_connection_scoped(server, &*root, person, scope).await
            }
        });
        let (rd, mut wr) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(rd).lines();
        let mut line = serde_json::to_string(&say).unwrap();
        line.push('\n');
        wr.write_all(line.as_bytes()).await.unwrap();
        let answer: Response =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(answer, Response::ConsentRelayingTaken);
        assert_eq!(book.current(), Some(501), "taken while it is open");
        drop(wr);
        drop(lines);
        served.await.unwrap().unwrap();
        assert_eq!(book.current(), None, "gone with its connection");

        let root_peer = tunnel_core::localapi::ClientPeer {
            uid: Some(0),
            ..person.clone()
        };
        let answer = round_trip(root.clone(), root_peer, scope, &say).await;
        assert!(matches!(answer, Some(Response::Error { .. })), "{answer:?}");
        assert_eq!(book.current(), None, "root is no per-user half");

        let elsewhere: Arc<dyn LocalApiState> = Arc::new(half(consent_broker("refuses")));
        let answer = round_trip(elsewhere, person, scope, &say).await;
        assert!(matches!(answer, Some(Response::Error { .. })), "{answer:?}");
    }

    /// FR-155 P3b, M66 (the LocalAPI writers) — the device's name,
    /// `ConfigSet`, the external password's set and clear, with the one-row
    /// lock held by another run past their 10 s: each is refused with a line
    /// that names the lock and says what did not happen; root's file and the
    /// daemon's name are as before. Free, each lands. The routes' part is the
    /// reconciler's cell of the same name.
    #[tokio::test(start_paused = true)]
    async fn a_local_change_with_the_lock_held_is_refused_and_changes_nothing() {
        use crate::one_row::write::INTERACTIVE_WITHIN;
        use crate::one_row::write::testing::{FakeLock, gate};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.machine_name = "old-name".into();
        crate::config::save(&path, &cfg).unwrap();
        let lock = FakeLock::new();
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "old-name".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("p3b-m66"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(path.clone(), Arc::new(tokio::sync::Mutex::new(())))
        .with_write_gate(gate(&lock));
        let bytes = std::fs::read(&path).unwrap();
        lock.hold_elsewhere(true);

        let start = tokio::time::Instant::now();
        #[cfg_attr(not(feature = "external-access"), allow(unused_mut))]
        let mut answers = vec![
            (
                "the device's name was not changed",
                st.set_device_name("new-name").await,
            ),
            (
                "local_restart_enabled was not changed",
                st.config_set("local_restart_enabled", Some("true")).await,
            ),
            (
                "the external-access password was not cleared",
                st.external_password_clear().await,
            ),
            (
                "the list of browsers was not changed",
                st.trusted_browsers(BrowsersAsk::Reset).await,
            ),
        ];
        #[cfg(feature = "external-access")]
        answers.push((
            "the external-access password was not set",
            st.external_password_set(&Secret("a long enough passphrase".into()))
                .await,
        ));
        let verbs = answers.len() as u32;
        for (said, answer) in answers {
            match answer {
                Response::Error { message } => {
                    assert!(message.starts_with(said), "{message}");
                    assert!(
                        message.contains(crate::one_row::ONE_ROW_LOCK)
                            && message.contains("Nothing has changed"),
                        "{message}"
                    );
                }
                other => panic!("{said}: went through with the lock held: {other:?}"),
            }
        }
        assert!(
            start.elapsed() >= INTERACTIVE_WITHIN * verbs,
            "each waited its 10 s"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "root's file as before"
        );
        assert_eq!(st.status().name, "old-name", "the daemon's name as before");

        lock.hold_elsewhere(false);
        assert!(matches!(
            st.set_device_name("new-name").await,
            Response::DeviceNameSet { .. }
        ));
        assert!(matches!(
            st.config_set("local_restart_enabled", Some("true")).await,
            Response::ConfigUpdated { .. }
        ));
        assert!(matches!(
            st.external_password_clear().await,
            Response::ExternalPassword(_)
        ));
        assert_eq!(crate::config::load(&path).unwrap().machine_name, "new-name");
        assert_eq!(
            lock.alive.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "let go after each change"
        );
    }

    #[tokio::test]
    async fn set_device_name_persists_and_updates_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.machine_name = "old-name".into();
        crate::config::save(&path, &cfg).unwrap();

        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "old-name".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("rename"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(path.clone(), Arc::new(tokio::sync::Mutex::new(())));

        // Rejections: empty + oversized names never touch the config.
        assert!(matches!(
            st.set_device_name("   ").await,
            Response::Error { .. }
        ));
        assert!(matches!(
            st.set_device_name(&"x".repeat(80)).await,
            Response::Error { .. }
        ));
        assert_eq!(crate::config::load(&path).unwrap().machine_name, "old-name");

        // Happy path: trimmed, persisted, and live in status() immediately.
        match st.set_device_name("  new-name  ").await {
            Response::DeviceNameSet { name } => assert_eq!(name, "new-name"),
            other => panic!("expected DeviceNameSet, got {other:?}"),
        }
        assert_eq!(st.status().name, "new-name");
        assert_eq!(crate::config::load(&path).unwrap().machine_name, "new-name");

        // Without a persist target the verb is a clean unsupported error.
        let (_tx2, rx2) = watch::channel(view());
        let bare = DaemonState::new(
            "aid".into(),
            "n".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx2,
            consent_broker("rename2"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        assert!(matches!(
            bare.set_device_name("x").await,
            Response::Error { .. }
        ));
    }

    /// FR-43 P3a — a worker with no enrollment answers every verb that needs a
    /// server at once, with the way to reach the root half. The control is the
    /// same verbs on an enrolled daemon: its rename lands in the file.
    #[tokio::test]
    async fn a_worker_with_no_enrollment_sends_a_server_verb_to_the_root_half() {
        fn state(tag: &str, path: &std::path::Path) -> DaemonState {
            let (_tx, rx) = watch::channel(view());
            DaemonState::new(
                String::new(),
                "mac".into(),
                DaemonMode::Service,
                None,
                Arc::new(AtomicBool::new(true)),
                rx,
                consent_broker(tag),
                None,
                crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                empty_rtt_cache(),
            )
            .with_config_persist(path.to_path_buf(), Arc::new(tokio::sync::Mutex::new(())))
        }
        fn is_refusal(r: &Response) -> bool {
            matches!(r, Response::Error { message } if message.contains("`sudo`"))
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.machine_name = "from-the-file".into();
        crate::config::save(&path, &cfg).unwrap();

        let worker = state("p3a-worker", &path).with_no_enrollment(true);
        assert!(is_refusal(
            &worker.create_forward("n", 1, "r:1", "auto", "").await
        ));
        assert!(is_refusal(&worker.create_socks5("n", 1, "auto").await));
        assert!(is_refusal(&worker.set_device_name("renamed").await));
        assert!(is_refusal(&worker.exec_remote("n", "sh", "id", 1000).await));
        assert!(is_refusal(&worker.ssh_session("n", "key", 60).await));
        assert!(is_refusal(&worker.external_password_status().await));
        assert!(is_refusal(&worker.external_password_clear().await));
        assert_eq!(
            crate::config::load(&path).unwrap().machine_name,
            "from-the-file",
            "a refused verb writes nothing"
        );

        let enrolled = state("p3a-enrolled", &path);
        assert!(matches!(
            enrolled.set_device_name("renamed").await,
            Response::DeviceNameSet { .. }
        ));
        assert_eq!(crate::config::load(&path).unwrap().machine_name, "renamed");
        assert!(matches!(
            enrolled.external_password_status().await,
            Response::ExternalPassword(_)
        ));
    }

    /// FR-43 P3a — Devices and Mesh never reach the worker's own `self_view`,
    /// whose row points at the stand-in. Off a Mac there is no root half to ask,
    /// so the answer says the server is out of reach; the same label on the
    /// same registry with the flag off is resolved against the worker's own row.
    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn a_worker_with_no_enrollment_never_asks_its_own_server() {
        fn state(tag: &str, no_enrollment: bool) -> DaemonState {
            let (_tx, rx) = watch::channel(view());
            let registry: crate::self_view::OrgHttpRegistry =
                Arc::new(Mutex::new(vec![crate::self_view::OrgHttp {
                    label: "primary".into(),
                    server_url: "http://127.0.0.1:9".into(),
                    token: crate::token_slot::TokenSlot::new("stand-in-secret"),
                    primary: true,
                    enabled: true,
                }]));
            DaemonState::new(
                String::new(),
                "mac".into(),
                DaemonMode::Service,
                None,
                Arc::new(AtomicBool::new(true)),
                rx,
                consent_broker(tag),
                None,
                crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                empty_rtt_cache(),
            )
            .with_org_http(registry)
            .with_no_enrollment(no_enrollment)
        }
        let q = tunnel_core::localapi::DevicesQuery::default();

        let worker = state("p3a-views", true);
        for answer in [
            worker.devices("ghost", &q).await,
            worker.mesh("ghost").await,
        ] {
            assert!(
                matches!(answer, Response::Upstream { ref code, .. } if code == "server_unreachable"),
                "{answer:?}"
            );
        }

        let enrolled = state("p3a-views-control", false);
        assert!(matches!(
            enrolled.devices("ghost", &q).await,
            Response::Upstream { ref code, .. } if code == "unknown_org"
        ));
    }

    /// FR-84 D5b — the verbs reach the self-view only when a registry was
    /// attached; without one the answer is the named `unsupported`, never a
    /// bare error a client could mistake for "no devices".
    #[tokio::test]
    async fn devices_and_mesh_route_through_the_attached_registry() {
        fn state(tag: &str) -> DaemonState {
            let (_tx, rx) = watch::channel(view());
            DaemonState::new(
                "aid".into(),
                "host".into(),
                DaemonMode::Service,
                None,
                Arc::new(AtomicBool::new(true)),
                rx,
                consent_broker(tag),
                None,
                crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                empty_rtt_cache(),
            )
        }
        let q = tunnel_core::localapi::DevicesQuery::default();

        let bare = state("dv-bare");
        assert!(matches!(
            bare.devices("", &q).await,
            Response::Upstream { ref code, .. } if code == "unsupported"
        ));
        assert!(matches!(
            bare.mesh("").await,
            Response::Upstream { ref code, .. } if code == "unsupported"
        ));

        // With a registry, the org is resolved BEFORE any request: an unknown
        // label is named as such (no server is contacted — none exists here).
        let registry: crate::self_view::OrgHttpRegistry =
            Arc::new(Mutex::new(vec![crate::self_view::OrgHttp {
                label: "primary".into(),
                server_url: "https://example.invalid".into(),
                token: crate::token_slot::TokenSlot::new("tok"),
                primary: true,
                enabled: true,
            }]));
        let wired = state("dv-wired").with_org_http(registry);
        assert!(matches!(
            wired.devices("ghost", &q).await,
            Response::Upstream { ref code, .. } if code == "unknown_org"
        ));
    }

    /// FR-84 D4 — `files_dir` is gated in the daemon's `ConfigSet` BEFORE
    /// the save: a folder this writer would refuse at use time (a system
    /// root; a path that is a file) never reaches the config, the refusal
    /// travels verbatim, and nothing is re-seeded. An accepted folder is
    /// created, persisted, live for the next drop at once — which is why
    /// the surface reports the key `restart_required = false` — and shown
    /// on `status()`.
    #[tokio::test]
    async fn config_set_files_dir_is_gated_before_the_save_and_live_after_it() {
        let _lock = crate::files::FILES_DIR_TEST_LOCK.lock().await;
        crate::files::set_files_dir(None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("files-dir"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(path.clone(), Arc::new(tokio::sync::Mutex::new(())));

        // Refused by placement: a system root. The surface would refuse this
        // too; the daemon refuses it first and persists nothing.
        let system_dir = if cfg!(windows) {
            r"C:\Windows\Temp\roomler-drops"
        } else {
            "/usr/roomler-drops"
        };
        match st.config_set("files_dir", Some(system_dir)).await {
            Response::Error { message } => {
                assert!(message.contains("must not be under"), "{message}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(crate::config::load(&path).unwrap().files_dir, None);
        assert_eq!(crate::files::configured_files_dir(), None);

        // Refused by reality — something only the daemon's disk can tell:
        // the path exists and is a FILE.
        let blocker = dir.path().join("not-a-folder");
        std::fs::write(&blocker, b"x").unwrap();
        match st
            .config_set("files_dir", Some(&blocker.to_string_lossy()))
            .await
        {
            Response::Error { message } => assert!(message.contains("not a folder"), "{message}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(crate::config::load(&path).unwrap().files_dir, None);

        // Accepted: created, persisted, live, on status.
        let good = dir.path().join("drops");
        let spelled = good.to_string_lossy().into_owned();
        match st.config_set("files_dir", Some(&spelled)).await {
            Response::ConfigUpdated { entry } => {
                assert!(!entry.restart_required, "files_dir is live");
                assert_eq!(entry.value.as_deref(), Some(spelled.as_str()));
            }
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
        assert!(good.is_dir(), "created at set time");
        assert_eq!(
            crate::config::load(&path).unwrap().files_dir.as_deref(),
            Some(spelled.as_str())
        );
        assert_eq!(
            crate::files::configured_files_dir().as_deref(),
            Some(spelled.as_str()),
            "re-seeded for the next drop without a restart"
        );
        assert_eq!(st.status().files_dir.as_deref(), Some(spelled.as_str()));

        // Cleared: back to the ladder, also live, and status still names
        // a folder.
        match st.config_set("files_dir", None).await {
            Response::ConfigUpdated { entry } => assert_eq!(entry.value, None),
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
        assert_eq!(crate::files::configured_files_dir(), None);
        let after = st.status().files_dir;
        assert!(after.is_some(), "the default ladder names a folder");
        assert_ne!(after.as_deref(), Some(spelled.as_str()));
    }

    /// FR-164 — `lock_from_session` is live, and only a set OF it moves the
    /// switch (as `files_dir`'s, #2886). A local `ConfigSet` of the key
    /// changes how every part reads the console's lock from the next reading
    /// on, with no restart, and a cleared key reads the session's own state
    /// first again. A set of another key leaves the switch where it is, even
    /// on a daemon whose file leaves the key unset. With
    /// `ROOMLERD_LOCK_FROM_SESSION` unset (CI) each set of the key moves the
    /// reading; a process that carries the variable reads the variable's
    /// value through every set, because it wins.
    #[tokio::test]
    async fn config_set_lock_from_session_is_live_and_no_other_set_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = |path: std::path::PathBuf, rx, tag: &str| {
            crate::config::save(&path, &crate::config::test_fixture()).unwrap();
            DaemonState::new(
                "aid".into(),
                "host".into(),
                DaemonMode::Service,
                None,
                Arc::new(AtomicBool::new(true)),
                rx,
                consent_broker(tag),
                None,
                crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                empty_rtt_cache(),
            )
            .with_config_persist(path, Arc::new(tokio::sync::Mutex::new(())))
        };
        let path = dir.path().join("config.toml");
        let (_tx, rx) = watch::channel(view());
        let st = daemon(path.clone(), rx, "lock-from-session");
        let (_other_tx, other_rx) = watch::channel(view());
        let other = daemon(
            dir.path().join("other.toml"),
            other_rx,
            "lock-from-session-other",
        );
        let env = tunnel_core::env::node_env("LOCK_FROM_SESSION");
        let reads = |device: Option<bool>| match env.as_deref() {
            None => device.unwrap_or(true),
            Some(v) => tunnel_core::env::flag_value(Some(v), true),
        };
        for (value, device) in [
            (Some("false"), Some(false)),
            (Some("true"), Some(true)),
            (Some("false"), Some(false)),
        ] {
            match st.config_set("lock_from_session", value).await {
                Response::ConfigUpdated { entry } => {
                    assert!(!entry.restart_required, "lock_from_session is live");
                }
                other => panic!("expected ConfigUpdated, got {other:?}"),
            }
            assert_eq!(
                crate::config::load(&path).unwrap().lock_from_session,
                device
            );
            assert_eq!(
                crate::lock_state::from_session(),
                reads(device),
                "set {value:?}"
            );
        }
        // A set of another key, on a daemon whose file leaves the key unset,
        // does not move the switch.
        match other
            .config_set("local_restart_enabled", Some("true"))
            .await
        {
            Response::ConfigUpdated { .. } => {}
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
        assert_eq!(
            crate::lock_state::from_session(),
            reads(Some(false)),
            "a set of another key moved the switch"
        );
        // Cleared: the session's own state first again.
        match st.config_set("lock_from_session", None).await {
            Response::ConfigUpdated { entry } => assert_eq!(entry.value, None),
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
        assert_eq!(crate::config::load(&path).unwrap().lock_from_session, None);
        assert_eq!(crate::lock_state::from_session(), reads(None));
    }

    /// FR-164 P2a — `lock_one_flight` is live as `lock_from_session` is, and
    /// only a set OF it moves its switch. With `ROOMLERD_LOCK_ONE_FLIGHT`
    /// unset (CI) each set of the key moves it; a process that carries the
    /// variable reads the variable's value through every set.
    #[tokio::test]
    async fn config_set_lock_one_flight_is_live_and_no_other_set_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = |path: std::path::PathBuf, rx, tag: &str| {
            crate::config::save(&path, &crate::config::test_fixture()).unwrap();
            DaemonState::new(
                "aid".into(),
                "host".into(),
                DaemonMode::Service,
                None,
                Arc::new(AtomicBool::new(true)),
                rx,
                consent_broker(tag),
                None,
                crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                empty_rtt_cache(),
            )
            .with_config_persist(path, Arc::new(tokio::sync::Mutex::new(())))
        };
        let path = dir.path().join("config.toml");
        let (_tx, rx) = watch::channel(view());
        let st = daemon(path.clone(), rx, "lock-one-flight");
        let (_other_tx, other_rx) = watch::channel(view());
        let other = daemon(
            dir.path().join("other.toml"),
            other_rx,
            "lock-one-flight-other",
        );
        let env = tunnel_core::env::node_env("LOCK_ONE_FLIGHT");
        let reads = |device: Option<bool>| match env.as_deref() {
            None => device.unwrap_or(true),
            Some(v) => tunnel_core::env::flag_value(Some(v), true),
        };
        for (value, device) in [
            (Some("false"), Some(false)),
            (Some("true"), Some(true)),
            (Some("false"), Some(false)),
        ] {
            match st.config_set("lock_one_flight", value).await {
                Response::ConfigUpdated { entry } => {
                    assert!(!entry.restart_required, "lock_one_flight is live");
                }
                other => panic!("expected ConfigUpdated, got {other:?}"),
            }
            assert_eq!(crate::config::load(&path).unwrap().lock_one_flight, device);
            assert_eq!(
                crate::lock_state::one_flight(),
                reads(device),
                "set {value:?}"
            );
        }
        // A set of another key, on a daemon whose file leaves the key unset,
        // does not move the switch.
        match other
            .config_set("local_restart_enabled", Some("true"))
            .await
        {
            Response::ConfigUpdated { .. } => {}
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
        assert_eq!(
            crate::lock_state::one_flight(),
            reads(Some(false)),
            "a set of another key moved the switch"
        );
        // Cleared: each kind shares one reading in flight again.
        match st.config_set("lock_one_flight", None).await {
            Response::ConfigUpdated { entry } => assert_eq!(entry.value, None),
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
        assert_eq!(crate::config::load(&path).unwrap().lock_one_flight, None);
        assert_eq!(crate::lock_state::one_flight(), reads(None));
    }

    /// #4853 — `lock_on_end_grace` is live, and only a set OF it moves its
    /// switch, by equality: `lock_on_end`, whose name it begins with, does
    /// not. With `ROOMLERD_LOCK_ON_END_GRACE` unset (CI) each set of the key
    /// moves it; a process that carries the variable reads its value through
    /// every set.
    #[tokio::test]
    async fn config_set_lock_on_end_grace_is_live_and_no_other_set_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("lock-on-end-grace"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(path.clone(), Arc::new(tokio::sync::Mutex::new(())));
        let env = tunnel_core::env::node_env("LOCK_ON_END_GRACE");
        let on = |device| crate::lock_on_end::grace_setting(env.as_deref(), device);
        for (value, device) in [
            (Some("false"), Some(false)),
            (Some("true"), Some(true)),
            (Some("false"), Some(false)),
            (None, None),
        ] {
            match st.config_set("lock_on_end_grace", value).await {
                Response::ConfigUpdated { entry } => {
                    assert_eq!(entry.value.as_deref(), value);
                    assert!(!entry.restart_required, "lock_on_end_grace is live");
                }
                other => panic!("expected ConfigUpdated, got {other:?}"),
            }
            assert_eq!(crate::lock_on_end::grace_on(), on(device), "{value:?}");
        }
        // The file changes under the daemon, and another key is set: the
        // switch stays where the last set of ITS key left it.
        let mut cfg = crate::config::load(&path).unwrap();
        crate::config_surface::apply(&mut cfg, "lock_on_end_grace", Some("false")).unwrap();
        crate::config::save(&path, &cfg).unwrap();
        for (key, value) in [("local_restart_enabled", "true"), ("lock_on_end", "never")] {
            match st.config_set(key, Some(value)).await {
                Response::ConfigUpdated { .. } => {}
                other => panic!("expected ConfigUpdated, got {other:?}"),
            }
            assert_eq!(crate::lock_on_end::grace_on(), on(None), "set of {key}");
        }
    }

    #[test]
    fn consent_decide_hex_guard_rejects_unsafe_session_ids() {
        // The guard fires BEFORE any filesystem write, so a bad id is a pure
        // no-op — traversal / separators / wrong-length are all rejected.
        assert!(is_hex_object_id("0123456789abcdef01234567"));
        assert!(is_hex_object_id("6A11682E804368D30EDF57C6")); // upper-case hex ok
        assert!(!is_hex_object_id("6a11682e804368d30edf57c")); // 23 chars
        assert!(!is_hex_object_id("6a11682e804368d30edf57c6z")); // 25 / non-hex
        assert!(!is_hex_object_id("../../etc/passwd"));
        assert!(!is_hex_object_id("6a11682e804368d30edf57c6.approve"));
        assert!(!is_hex_object_id(""));
    }

    // A tokio test although nothing here awaits (#2886): under `overlay-l3`,
    // `status()` reads the LAN captures off `netstate::handle()`, whose
    // process-wide monitor is spawned lazily by its FIRST caller and needs a
    // tokio context (the daemon only asks from inside the runtime). As a
    // plain `#[test]` this was red whenever it got there before any async
    // test did — 13 of 30 runs of this module alone — and green by luck in
    // the full suite, where an earlier async test had usually paid the spawn.
    #[tokio::test]
    async fn status_and_peers_track_connected_flag() {
        let connected = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = watch::channel(view());
        let consent = crate::consent::ConsentBroker::new(
            crate::consent::Mode::AutoGrant,
            std::env::temp_dir().join(format!("roomler-las-consent-{}", std::process::id())),
        )
        .unwrap();
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            Some("tid".into()),
            connected.clone(),
            rx,
            consent,
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );

        // Identity + overlay IP are always reported; connected reflects the flag.
        let s = st.status();
        assert_eq!(s.node_id, "aid");
        assert_eq!(s.name, "host");
        assert_eq!(s.tenant_id.as_deref(), Some("tid"));
        assert_eq!(s.overlay_ip.as_deref(), Some("100.64.0.2"));
        assert!(!s.connected);

        // #4367 — the peer the mesh still holds is listed while the WS is
        // down, marked as last known (no org rows here, so no loss time)…
        let kept = st.peers();
        assert_eq!(kept.len(), 1, "the mesh outlives the WS: {kept:?}");
        assert_eq!(kept[0].control_down, Some(ControlDown { since_ms: None }));

        // …and live, unmarked, once connected.
        connected.store(true, Ordering::Relaxed);
        assert!(st.status().connected);
        let peers = st.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].connection, ConnectionType::Relay);
        assert_eq!(peers[0].control_down, None);

        // Flows are empty on the agent side in P1.
        assert!(st.flows().is_empty());
    }

    #[test]
    fn peers_fill_rtt_from_fresh_cache_and_drop_stale() {
        // The `view()` peer is a Relay with overlay_ip 100.64.0.1.
        let (_tx, rx) = watch::channel(view());
        let cache = empty_rtt_cache();
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("rtt"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            cache.clone(),
        );

        // Fresh cache entry → surfaced as rtt_ms.
        cache
            .lock()
            .unwrap()
            .insert("100.64.0.1".into(), (52, Instant::now()));
        assert_eq!(st.peers()[0].rtt_ms, Some(52));

        // Stale entry (older than RTT_STALE) → dropped to None (fade to "—").
        let stale_at = Instant::now()
            .checked_sub(RTT_STALE + Duration::from_secs(1))
            .unwrap();
        cache
            .lock()
            .unwrap()
            .insert("100.64.0.1".into(), (52, stale_at));
        assert_eq!(st.peers()[0].rtt_ms, None);

        // Empty cache → None.
        cache.lock().unwrap().clear();
        assert_eq!(st.peers()[0].rtt_ms, None);
    }

    /// #4367 — the control socket is down, and the mesh still holds this
    /// device's peers: `peers` lists them. In the field read behind the issue,
    /// two devices lost only their control socket for an hour, an SSH session
    /// to each ran over the direct WireGuard path the whole time, and
    /// `roomler peers` on each said `(no peers)`.
    #[test]
    fn peers_the_data_plane_holds_are_listed_while_the_control_socket_is_down() {
        let mut held = view();
        let mut direct = held.peers[0].clone();
        direct.node_id = "n3".into();
        direct.name = "peer-b".into();
        direct.overlay_ip = Some("100.64.0.3".into());
        direct.overlay_ip6 = Some("fd72:6f6f:6d6c::6440:3".into());
        direct.connection = ConnectionType::Direct;
        held.peers.push(direct);
        let (_tx, rx) = watch::channel(held);
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            Some("tid".into()),
            // The control socket is down.
            Arc::new(AtomicBool::new(false)),
            rx,
            consent_broker("kept"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );

        let peers = st.peers();
        assert_eq!(peers.len(), 2, "the mesh still holds both peers: {peers:?}");
        assert_eq!(peers[0].connection, ConnectionType::Relay);
        assert_eq!(peers[1].connection, ConnectionType::Direct);
    }

    /// #4367 — one org row, as `run_cmd` seeds it: its own connected flag and
    /// the clock its loop's connected guard stamps.
    fn org_row(
        label: &str,
        tenant: &str,
        primary: bool,
        connected: &Arc<AtomicBool>,
        lost_at_ms: u64,
    ) -> OrgRuntime {
        OrgRuntime {
            label: label.into(),
            server_url: "https://example.invalid".into(),
            tenant_id: tenant.into(),
            agent_id: format!("agent-{label}"),
            primary,
            enabled: true,
            connected: connected.clone(),
            terminal_error: Arc::new(Mutex::new(None)),
            updates_ignored: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            overlay_mode: "tun",
            token: crate::token_slot::TokenSlot::new("token"),
            control_lost_at_ms: Arc::new(std::sync::atomic::AtomicU64::new(lost_at_ms)),
            credentials: Default::default(),
        }
    }

    /// A view holding one peer, told apart by `node`.
    fn view_of(node: &str, ip: &str) -> OverlayView {
        let mut v = view();
        v.peers[0].node_id = node.into();
        v.peers[0].name = format!("peer-{node}");
        v.peers[0].overlay_ip = Some(ip.into());
        v.peers[0].overlay_ip6 = None;
        v
    }

    /// A daemon state for tenant `t0`, with the runtime probe the test gives.
    fn probed_state(
        tag: &str,
        connected: &Arc<AtomicBool>,
        primary_view: OverlayView,
        runtime_alive: RuntimeAlive,
    ) -> DaemonState {
        let (_tx, rx) = watch::channel(primary_view);
        DaemonState::for_daemon(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            Some("t0".into()),
            connected.clone(),
            rx,
            consent_broker(tag),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
            runtime_alive,
        )
    }

    /// Each listed peer's org and mark, in list order.
    fn marks_of(st: &DaemonState) -> Vec<(String, Option<ControlDown>)> {
        st.peers()
            .into_iter()
            .map(|p| (p.org, p.control_down))
            .collect()
    }

    fn lost_at(ms: u64) -> Option<ControlDown> {
        Some(ControlDown { since_ms: Some(ms) })
    }

    /// #4367 — a kept peer carries the time this device lost its control
    /// socket (the primary row's clock), and is live and unmarked again once
    /// the socket is back.
    #[test]
    fn a_kept_peer_carries_when_the_socket_was_lost_and_is_live_once_it_is_back() {
        const LOST_AT: u64 = 1_764_000_000_000;
        let connected = Arc::new(AtomicBool::new(false));
        let st = probed_state("since", &connected, view(), Arc::new(|_: &str| true)).with_orgs(
            Arc::new(Mutex::new(vec![org_row(
                "primary", "t0", true, &connected, LOST_AT,
            )])),
        );

        assert_eq!(
            marks_of(&st),
            vec![(String::new(), lost_at(LOST_AT))],
            "kept, marked with the loss time; a single-org device's rows stay unlabelled"
        );

        connected.store(true, Ordering::Release);
        assert_eq!(
            marks_of(&st),
            vec![(String::new(), None)],
            "live again, no mark"
        );
    }

    /// #4367 — what still lists none while the socket is down: an org whose
    /// runtime is gone (it ended, or the overlay was turned off; its view
    /// keeps the last list either way), and a daemon that has not joined since
    /// its start (the view is empty). The probe is asked for this tenant.
    #[test]
    fn a_data_plane_that_is_gone_lists_none_while_the_socket_is_down() {
        let connected = Arc::new(AtomicBool::new(false));

        let gone = probed_state("gone", &connected, view(), Arc::new(|_: &str| false));
        assert!(
            gone.peers().is_empty(),
            "the runtime is gone: its last list is not what the mesh holds"
        );

        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let ours = probed_state(
            "ours",
            &connected,
            view(),
            Arc::new(move |t: &str| {
                seen.lock().unwrap().push(t.to_string());
                t == "t0"
            }),
        );
        assert_eq!(ours.peers().len(), 1);
        assert_eq!(*asked.lock().unwrap(), vec!["t0".to_string()]);

        let unjoined = probed_state(
            "unjoined",
            &connected,
            OverlayView::default(),
            Arc::new(|_: &str| true),
        );
        assert!(
            unjoined.peers().is_empty(),
            "nothing joined since the start"
        );

        // Up: the live list, unmarked.
        connected.store(true, Ordering::Release);
        assert_eq!(marks_of(&ours), vec![(String::new(), None)]);
    }

    /// #4367 — an org that ended lists none while its socket is down: one
    /// whose loop stopped for good (a final goodbye from that org's server)
    /// and one that is disabled. A secondary whose socket is down and whose
    /// runtime runs is kept and marked; the primary, up, is live.
    #[test]
    fn an_org_that_ended_lists_none_while_its_socket_is_down() {
        let up = Arc::new(AtomicBool::new(true));
        let down = Arc::new(AtomicBool::new(false));
        let removed = org_row("removed", "t1", false, &down, 1);
        *removed.terminal_error.lock().unwrap() = Some("removed from the org".into());
        let mut disabled = org_row("disabled", "t2", false, &down, 2);
        disabled.enabled = false;
        let kept = org_row("kept", "t3", false, &down, 3);
        let rows = vec![
            org_row("primary", "t0", true, &up, 0),
            removed,
            disabled,
            kept,
        ];
        let views: Vec<(String, watch::Sender<OverlayView>)> = ["removed", "disabled", "kept"]
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let (tx, _) = watch::channel(view_of(label, &format!("100.64.1.{i}")));
                (format!("t{}", i + 1), tx)
            })
            .collect();
        let st = probed_state("ended", &up, view(), Arc::new(|_: &str| true))
            .with_orgs(Arc::new(Mutex::new(rows)))
            .with_org_views(Arc::new(Mutex::new(views)));

        assert_eq!(
            marks_of(&st),
            vec![
                ("primary".to_string(), None),
                ("kept".to_string(), lost_at(3))
            ]
        );
    }

    /// #4367 — a view whose org has no row any more (the org is gone) lists
    /// none, whatever the primary's socket says.
    #[test]
    fn a_view_whose_org_has_no_row_lists_none() {
        let up = Arc::new(AtomicBool::new(true));
        let (tx, _) = watch::channel(view_of("ghost", "100.64.1.9"));
        let st = probed_state("ghost", &up, view(), Arc::new(|_: &str| true))
            .with_orgs(Arc::new(Mutex::new(vec![org_row(
                "primary", "t0", true, &up, 0,
            )])))
            .with_org_views(Arc::new(Mutex::new(vec![("t1".to_string(), tx)])));

        assert_eq!(marks_of(&st), vec![("primary".to_string(), None)]);
    }

    /// #4367 — each org is listed by its OWN control socket. Three orgs, each
    /// socket down in turn: only that org's peers are marked, with that org's
    /// own loss time. An org whose runtime is gone lists none. Before, the
    /// primary's socket alone decided: down, it hid every org; up, it listed
    /// a secondary whose own socket was down as live.
    #[test]
    fn each_org_is_listed_and_marked_by_its_own_control_socket() {
        let labels = ["primary", "acme", "beta"];
        let flags: Vec<Arc<AtomicBool>> = labels
            .iter()
            .map(|_| Arc::new(AtomicBool::new(true)))
            .collect();
        let rows: Vec<OrgRuntime> = labels
            .iter()
            .enumerate()
            .map(|(i, label)| org_row(label, &format!("t{i}"), i == 0, &flags[i], 1_000 + i as u64))
            .collect();
        let views: Vec<(String, watch::Sender<OverlayView>)> = labels[1..]
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let (tx, _) = watch::channel(view_of(label, &format!("100.64.{}.1", i + 1)));
                (format!("t{}", i + 1), tx)
            })
            .collect();
        let dead: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let probe_dead = dead.clone();
        let st = probed_state(
            "three",
            &flags[0],
            view_of("primary", "100.64.0.1"),
            Arc::new(move |t: &str| probe_dead.lock().unwrap().as_deref() != Some(t)),
        )
        .with_orgs(Arc::new(Mutex::new(rows)))
        .with_org_views(Arc::new(Mutex::new(views)));
        let live = |label: &str| -> (String, Option<ControlDown>) { (label.to_string(), None) };

        assert_eq!(
            marks_of(&st),
            vec![live("primary"), live("acme"), live("beta")],
            "every socket up"
        );

        for (i, label) in labels.iter().enumerate() {
            flags[i].store(false, Ordering::Release);
            let want: Vec<_> = labels
                .iter()
                .enumerate()
                .map(|(j, l)| {
                    if j == i {
                        (l.to_string(), lost_at(1_000 + j as u64))
                    } else {
                        live(l)
                    }
                })
                .collect();
            assert_eq!(marks_of(&st), want, "{label}'s socket down");
            flags[i].store(true, Ordering::Release);
        }

        // A socket down and its runtime gone: that org lists none.
        flags[1].store(false, Ordering::Release);
        *dead.lock().unwrap() = Some("t1".into());
        assert_eq!(marks_of(&st), vec![live("primary"), live("beta")]);
        flags[1].store(true, Ordering::Release);
        flags[0].store(false, Ordering::Release);
        *dead.lock().unwrap() = Some("t0".into());
        assert_eq!(marks_of(&st), vec![live("acme"), live("beta")]);
    }

    /// #4461 — a runtime that ended on its own, its org's control socket up,
    /// lists none: its view keeps the last list it published, and nothing
    /// carries those peers any more.
    #[test]
    fn a_runtime_that_ended_lists_none_while_the_socket_is_up() {
        let up = Arc::new(AtomicBool::new(true));
        let ended = Arc::new(Mutex::new("t1"));
        let probe_ended = ended.clone();
        let views: OrgViewRegistry = Default::default();
        org_view(&views, &org_entry("acme", "t1")).send_replace(view_of("acme", "100.64.1.1"));
        let st = probed_state(
            "ended-up",
            &up,
            view(),
            Arc::new(move |t: &str| *probe_ended.lock().unwrap() != t),
        )
        .with_orgs(Arc::new(Mutex::new(vec![
            org_row("primary", "t0", true, &up, 0),
            org_row("acme", "t1", false, &up, 0),
        ])))
        .with_org_views(views);

        assert_eq!(marks_of(&st), vec![("primary".to_string(), None)]);
        *ended.lock().unwrap() = "t0";
        assert_eq!(marks_of(&st), vec![("acme".to_string(), None)]);
    }

    /// #4461 — an org whose loop is spawned again is listed once, from what
    /// its runtime published last. The runtime may be the one of the loop
    /// before, which the new loop re-attached and which still publishes to the
    /// channel it was started with, or a fresh one with the new loop's.
    #[test]
    fn a_respawned_org_is_listed_once_whichever_runtime_publishes() {
        let up = Arc::new(AtomicBool::new(true));
        let views: OrgViewRegistry = Default::default();
        let st = probed_state("respawn", &up, view(), Arc::new(|_: &str| true))
            .with_orgs(Arc::new(Mutex::new(vec![
                org_row("primary", "t0", true, &up, 0),
                org_row("acme", "t1", false, &up, 0),
            ])))
            .with_org_views(views.clone());
        let listed = || -> Vec<String> { st.peers().into_iter().map(|p| p.node_id).collect() };

        let first = org_view(&views, &org_entry("acme", "t1"));
        first.send_replace(view_of("before", "100.64.1.1"));
        assert_eq!(listed(), ["n2", "before"]);

        let again = org_view(&views, &org_entry("acme", "t1"));
        first.send_replace(view_of("reattached", "100.64.1.2"));
        assert_eq!(listed(), ["n2", "reattached"]);
        again.send_replace(view_of("fresh", "100.64.1.3"));
        assert_eq!(listed(), ["n2", "fresh"]);
    }

    /// The config entry a secondary's view is registered under.
    fn org_entry(label: &str, tenant: &str) -> crate::config::OrgEntry {
        crate::config::OrgEntry {
            label: label.into(),
            server_url: "https://example.invalid".into(),
            ws_url: None,
            agent_token: "token".into(),
            agent_id: format!("agent-{label}"),
            tenant_id: tenant.into(),
            enabled: true,
            overlay_mode: Default::default(),
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        }
    }

    /// Each listed peer as "org/node", for a device whose rows are the
    /// primary and `rows`, every socket up and every runtime running.
    fn listed_of(tag: &str, rows: &[(&str, &str)], views: OrgViewRegistry) -> Vec<String> {
        let up = Arc::new(AtomicBool::new(true));
        let mut all = vec![org_row("primary", "t0", true, &up, 0)];
        all.extend(rows.iter().map(|(l, t)| org_row(l, t, false, &up, 0)));
        let st = probed_state(tag, &up, view(), Arc::new(|_: &str| true))
            .with_orgs(Arc::new(Mutex::new(all)))
            .with_org_views(views);
        st.peers()
            .iter()
            .map(|p| format!("{}/{}", p.org, p.node_id))
            .collect()
    }

    /// #4461 — an org added under the label of one that left (`org rm` frees
    /// it while the daemon runs on) lists its own peers alone. Nothing ends the
    /// left org's runtime before the daemon does: it publishes on, to its own
    /// view.
    #[test]
    fn an_org_given_the_label_of_one_that_left_lists_its_own_peers_alone() {
        let views: OrgViewRegistry = Default::default();
        let left = org_view(&views, &org_entry("acme", "t1"));
        let next = org_view(&views, &org_entry("acme", "t2"));
        next.send_replace(view_of("next", "100.64.2.1"));
        left.send_replace(view_of("left", "100.64.1.1"));

        assert_eq!(
            listed_of("label-reuse", &[("acme", "t2")], views),
            ["primary/n2", "acme/next"]
        );
    }

    /// #4461 — an org that left and is added again under another label is
    /// listed once, by the new one, whichever loop's runtime publishes: the
    /// tenant has one view. The row of the label it had stays until the daemon
    /// restarts.
    #[test]
    fn an_org_back_under_another_label_is_listed_once_by_the_new_one() {
        let views: OrgViewRegistry = Default::default();
        let first = org_view(&views, &org_entry("acme", "t1"));
        let _again = org_view(&views, &org_entry("work", "t1"));
        first.send_replace(view_of("reattached", "100.64.1.1"));

        assert_eq!(
            listed_of("label-change", &[("acme", "t1"), ("work", "t1")], views),
            ["primary/n2", "work/reattached"]
        );
    }

    /// #4461 — a config that repeats an `[[orgs]]` entry has a row for each, as
    /// `run_cmd` makes them: the first runs, and the second, refused, never
    /// does. That newest row hides no peer of the org that runs, and neither row
    /// lists one once the org's runtime ended.
    #[test]
    fn a_repeated_entry_the_daemon_refuses_hides_no_peer_of_the_org_that_runs() {
        let mut cfg = crate::config::test_fixture();
        cfg.orgs = vec![org_entry("acme", "t1"), org_entry("acme-2", "t1")];
        let up = Arc::new(AtomicBool::new(true));
        let never = Arc::new(AtomicBool::new(false));
        let views: OrgViewRegistry = Default::default();
        let mut rows = vec![org_row("primary", "t0", true, &up, 0)];
        for (org, problem) in cfg.partition_runnable_orgs() {
            let connected = if problem.is_none() { &up } else { &never };
            let mut row = org_row(&org.label, &org.tenant_id, false, connected, 0);
            row.terminal_error = Arc::new(Mutex::new(problem));
            rows.push(row);
        }
        let refused = |r: &OrgRuntime| r.terminal_error.lock().unwrap().is_some();
        assert_eq!(
            rows.iter().map(refused).collect::<Vec<_>>(),
            [false, false, true],
            "control: the repeated entry alone is refused"
        );
        org_view(&views, &cfg.orgs[0]).send_replace(view_of("live", "100.64.1.1"));

        let runs = Arc::new(AtomicBool::new(true));
        let probe = runs.clone();
        let st = probed_state(
            "repeated",
            &up,
            view(),
            Arc::new(move |t: &str| t == "t0" || probe.load(Ordering::Acquire)),
        )
        .with_orgs(Arc::new(Mutex::new(rows)))
        .with_org_views(views);
        let listed = || -> Vec<String> {
            st.peers()
                .iter()
                .map(|p| format!("{}/{}", p.org, p.node_id))
                .collect()
        };

        assert_eq!(listed(), ["primary/n2", "acme/live"]);
        runs.store(false, Ordering::Release);
        assert_eq!(listed(), ["primary/n2"]);
    }

    #[test]
    fn tunnel_override_only_fills_carrier_gaps_and_respects_precedence() {
        fn peer(agent: Option<&str>, conn: ConnectionType) -> PeerInfo {
            PeerInfo {
                node_id: "n".into(),
                name: "p".into(),
                org: String::new(),
                overlay_ip: None,
                overlay_ip6: None,
                online: true,
                connection: conn,
                upgrading: false,
                stalled: false,
                rtt_ms: None,
                last_seen_ms: None,
                agent_id: agent.map(|s| s.into()),
                relay_local: None,
                relay_dst: None,
                relay_kind: None,
                relay_transport: None,
                relay_server: None,
                why: None,
                probes: Vec::new(),
                debug: None,
                control_down: None,
            }
        }
        let tunneled: HashSet<String> = ["aid-1".to_string()].into_iter().collect();
        let mut peers = vec![
            peer(Some("aid-1"), ConnectionType::Blocked), // → Tunnel (gap + live flow)
            peer(Some("aid-1"), ConnectionType::Offline), // → Tunnel (gap + live flow)
            peer(Some("aid-1"), ConnectionType::Direct),  // stays Direct (carrier wins)
            peer(Some("aid-1"), ConnectionType::Relay),   // stays Relay (carrier wins)
            peer(Some("aid-2"), ConnectionType::Blocked), // stays Blocked (no flow)
            peer(None, ConnectionType::Blocked),          // stays Blocked (no agent_id)
        ];
        apply_tunnel_override(&mut peers, &tunneled);
        assert_eq!(peers[0].connection, ConnectionType::Tunnel);
        assert_eq!(peers[1].connection, ConnectionType::Tunnel);
        assert_eq!(peers[2].connection, ConnectionType::Direct);
        assert_eq!(peers[3].connection, ConnectionType::Relay);
        assert_eq!(peers[4].connection, ConnectionType::Blocked);
        assert_eq!(peers[5].connection, ConnectionType::Blocked);

        // Empty tunneled set → untouched.
        let mut p2 = vec![peer(Some("aid-1"), ConnectionType::Blocked)];
        apply_tunnel_override(&mut p2, &HashSet::new());
        assert_eq!(p2[0].connection, ConnectionType::Blocked);
    }

    // ── FR-84 D3: the restart verb, end to end on the daemon side ──────────

    use crate::supervision::{RESTART_RECORD_FILE, Supervision, SystemdUnit};

    /// A fresh config directory holding a real `config.toml` (the verb reads
    /// `local_restart_enabled` from the FILE), unique per test.
    fn restart_dir(tag: &str, enabled: bool) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("roomler-las-restart-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::test_fixture();
        cfg.local_restart_enabled = enabled;
        crate::config::save(&dir.join("config.toml"), &cfg).unwrap();
        dir
    }

    /// A `DaemonState` wired the way `run_cmd` wires it for the verb — as a
    /// freshly started process would be (its own handle, its own shutdown
    /// channel), over the config in `dir`.
    fn restart_state(
        dir: &std::path::Path,
        supervision: Supervision,
    ) -> (DaemonState, RestartHandle, watch::Receiver<bool>) {
        let (_ov_tx, ov_rx) = watch::channel(view());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let config = dir.join("config.toml");
        let restart = RestartHandle::new(
            supervision,
            shutdown_tx,
            // Just started — which only FR-43's worker minds, and it has its
            // own test (`a_young_macos_worker_waits_out_the_fr43_threshold`).
            // Not `now - 1h`: that panics on a runner booted under an hour ago.
            Instant::now(),
            crate::supervision::restart_record_path(&config),
        );
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            ov_rx,
            consent_broker("restart"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(config, Arc::new(tokio::sync::Mutex::new(())))
        .with_restart(restart.clone());
        (st, restart, shutdown_rx)
    }

    fn refusal(resp: Response) -> String {
        match resp {
            Response::Error { message } => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// The orphan `roomlerd run`: refused, nothing recorded, and even an
    /// explicit commit starts no shutdown — nothing was accepted.
    #[tokio::test]
    async fn restart_refused_when_unsupervised() {
        let dir = restart_dir("orphan", true);
        let (st, restart, shutdown) = restart_state(&dir, Supervision::None);
        let why = refusal(st.restart_daemon("apply").await);
        assert!(why.contains("not running under a service manager"), "{why}");
        assert!(
            !dir.join(RESTART_RECORD_FILE).exists(),
            "a refusal records nothing"
        );
        st.restart_commit();
        assert!(
            !*shutdown.borrow(),
            "a refused restart never shuts the daemon down"
        );
        assert_eq!(restart.accepted_exit_code(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `local_restart_enabled = false` in the file refuses — and the key is
    /// LIVE: turning it back on in the file is in force for the next request,
    /// no restart needed (which would be circular).
    #[tokio::test]
    async fn restart_refused_when_disabled_and_the_switch_is_live() {
        let dir = restart_dir("disabled", false);
        let (st, _restart, shutdown) = restart_state(&dir, Supervision::WindowsScm);
        let why = refusal(st.restart_daemon("apply").await);
        assert!(why.contains("local_restart_enabled = false"), "{why}");
        assert!(!*shutdown.borrow());
        // Same process, the file flipped back on through the LocalAPI.
        assert!(matches!(
            st.config_set("local_restart_enabled", Some("true")).await,
            Response::ConfigUpdated { .. }
        ));
        assert!(matches!(
            st.restart_daemon("apply").await,
            Response::DaemonRestarting { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Accepted: the answer names the supervisor's own exit code, the request
    /// is on disk BEFORE the answer, and the shutdown starts only at the
    /// commit — the LocalAPI loop's cue that the answer is out. A second ask
    /// in the same process is refused.
    #[tokio::test]
    async fn restart_accepted_records_first_and_shuts_down_only_on_commit() {
        let dir = restart_dir("accept", true);
        let (st, restart, shutdown) = restart_state(&dir, Supervision::WindowsScm);
        match st.restart_daemon("settings: overlay_enabled").await {
            Response::DaemonRestarting {
                supervisor,
                restart_by,
                exit_code,
                pid,
                started_at_ms,
                restart_within_s,
            } => {
                assert_eq!(supervisor, "scm");
                assert_eq!(restart_by, "supervisor");
                assert_eq!(exit_code, 0, "decide_exit_reaction(0) is Respawn");
                // #1684 — the SCM supervisor reports no stop+relaunch bound;
                // only systemd does. The caller keeps its fixed wait.
                assert_eq!(restart_within_s, None);
                // The same process identity `status` reports, so a waiting
                // caller can recognise the one that is leaving.
                let status = st.status();
                assert_eq!(Some(pid), status.pid);
                assert_eq!(Some(started_at_ms), status.started_at_ms);
            }
            other => panic!("expected DaemonRestarting, got {other:?}"),
        }
        let record = std::fs::read_to_string(dir.join(RESTART_RECORD_FILE)).unwrap();
        assert!(record.contains("settings: overlay_enabled"), "{record}");
        assert!(!*shutdown.borrow(), "armed, not yet committed");
        assert_eq!(restart.accepted_exit_code(), Some(0));
        st.restart_commit();
        assert!(
            *shutdown.borrow(),
            "the commit starts the internal shutdown"
        );
        let why = refusal(st.restart_daemon("again").await);
        assert!(why.contains("already under way"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #3164 — a Quit AppleEvent under launchd: armed with the code launchd
    /// relaunches (never 0, which `KeepAlive {SuccessfulExit: false}` reads as
    /// "stay down"), recorded, and the commit starts the same internal
    /// shutdown as the verb's. Against master's code there was no such arm:
    /// AppKit's quit ended the process with 0.
    #[tokio::test]
    async fn a_quit_under_launchd_is_armed_with_the_code_launchd_relaunches() {
        let dir = restart_dir("quit-launchd", true);
        let (_st, restart, shutdown) = restart_state(&dir, Supervision::Launchd);
        let code = restart.arm_for_quit("macOS asked roomlerd to quit (a Quit AppleEvent)");
        assert_eq!(code, Some(crate::watchdog::RESTART_REQUESTED_EXIT_CODE));
        assert_ne!(code, Some(0), "launchd never relaunches a 0");
        assert_eq!(restart.accepted_exit_code(), code);
        let record = std::fs::read_to_string(dir.join(RESTART_RECORD_FILE)).unwrap();
        assert!(record.contains("Quit AppleEvent"), "{record}");
        assert!(!*shutdown.borrow(), "armed, not yet committed");
        restart.commit();
        assert!(
            *shutdown.borrow(),
            "the commit starts the internal shutdown"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #3164 — a quit is honoured where a client's restart is refused: the
    /// owner's `local_restart_enabled = false`, the 30 s window after another
    /// restart, a young FR-43 worker. The process quits either way, so a
    /// refusal would only leave the device offline.
    #[tokio::test]
    async fn a_quit_restarts_where_the_verb_would_refuse() {
        let dir = restart_dir("quit-gates", false);
        // A restart moments ago, by the verb's record.
        crate::supervision::write_record(
            &dir.join(RESTART_RECORD_FILE),
            &crate::supervision::RestartRecord {
                at_ms: unix_now_ms(),
                pid: 1,
                supervisor: "macos-supervisor".into(),
                reason: "earlier".into(),
            },
        )
        .unwrap();
        let (st, restart, shutdown) = restart_state(&dir, Supervision::MacosSupervisor);
        let why = refusal(st.restart_daemon("apply").await);
        assert!(why.contains("local_restart_enabled = false"), "{why}");
        let code = restart.arm_for_quit("quit");
        assert_eq!(code, Some(crate::watchdog::RESTART_REQUESTED_EXIT_CODE));
        restart.commit();
        assert!(*shutdown.borrow());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #3164 — nothing relaunches a hand-run `roomlerd run`: a quit stays the
    /// stop it always was there, and nothing is armed, recorded or shut down
    /// by this path (AppKit ends the process itself).
    #[tokio::test]
    async fn a_quit_nothing_relaunches_arms_nothing() {
        let dir = restart_dir("quit-orphan", true);
        let (_st, restart, shutdown) = restart_state(&dir, Supervision::None);
        assert_eq!(restart.arm_for_quit("quit"), None);
        assert_eq!(restart.accepted_exit_code(), None);
        assert!(!dir.join(RESTART_RECORD_FILE).exists());
        restart.commit();
        assert!(
            !*shutdown.borrow(),
            "nothing was accepted, so nothing commits"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The loop bound survives the restart it bounds: the relaunched process
    /// (a new handle, nothing in memory) reads the record and refuses a
    /// second restart inside the window.
    #[tokio::test]
    async fn restart_rate_limit_binds_the_relaunched_process() {
        let dir = restart_dir("ratelimit", true);
        let (st, _restart, _shutdown) = restart_state(&dir, Supervision::WindowsTask);
        match st.restart_daemon("first").await {
            Response::DaemonRestarting {
                restart_by,
                exit_code,
                ..
            } => {
                assert_eq!(restart_by, "caller", "the task's restart is the caller's");
                assert_eq!(exit_code, crate::watchdog::RESTART_REQUESTED_EXIT_CODE);
            }
            other => panic!("expected DaemonRestarting, got {other:?}"),
        }
        drop(st);
        let (next, next_restart, next_shutdown) = restart_state(&dir, Supervision::WindowsTask);
        let why = refusal(next.restart_daemon("second").await);
        assert!(
            why.contains("s ago") && why.contains("try again in"),
            "{why}"
        );
        assert!(!*next_shutdown.borrow());
        assert_eq!(next_restart.accepted_exit_code(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Under systemd nothing is promised until systemd itself confirms it
    /// will restart THIS process. A test process is never a unit's main
    /// process (and on a host without systemd there is nobody to ask), so
    /// the answer here is always a refusal — the fail-closed direction.
    #[tokio::test]
    async fn systemd_restart_is_refused_unless_systemd_confirms() {
        let dir = restart_dir("systemd", true);
        let unit = SystemdUnit {
            name: "roomlerd.service",
            user: false,
        };
        let (st, restart, shutdown) = restart_state(&dir, Supervision::Systemd(unit));
        let why = refusal(st.restart_daemon("apply").await);
        assert!(why.contains("roomlerd.service"), "{why}");
        assert!(!dir.join(RESTART_RECORD_FILE).exists());
        assert!(!*shutdown.borrow());
        assert_eq!(restart.accepted_exit_code(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-96 P2b — a restart the daemon decides itself (its binary was
    /// replaced) goes through the verb's own gates: never an orphan, and
    /// under systemd only once systemd confirms. Nothing is recorded or
    /// armed by a refusal.
    #[tokio::test]
    async fn a_self_decided_restart_passes_the_verbs_gates() {
        let unit = SystemdUnit {
            name: "roomler.service",
            user: true,
        };
        for (name, supervision, needle) in [
            (
                "self-orphan",
                Supervision::None,
                "not running under a service manager",
            ),
            (
                "self-systemd",
                Supervision::Systemd(unit),
                "roomler.service",
            ),
        ] {
            let dir = restart_dir(name, true);
            let (_st, restart, shutdown) = restart_state(&dir, supervision);
            let why = restart
                .arm_from_within("FR-96 P2b: replaced")
                .await
                .expect_err("refused");
            assert!(why.contains(needle), "{name}: {why}");
            assert!(!dir.join(RESTART_RECORD_FILE).exists(), "{name}");
            restart.commit();
            assert!(
                !*shutdown.borrow(),
                "{name}: nothing armed, nothing shut down"
            );
            assert_eq!(restart.accepted_exit_code(), None, "{name}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The one gate it does not share: `local_restart_enabled` is the owner's
    /// switch for restarts LOCAL CLIENTS ask for, and nobody is asking. It is
    /// recorded before it is armed, and shuts down only on the commit.
    #[tokio::test]
    async fn a_self_decided_restart_ignores_the_local_clients_switch() {
        let dir = restart_dir("self-switch", false);
        let (st, restart, shutdown) = restart_state(&dir, Supervision::WindowsScm);
        // The verb itself refuses on that switch…
        let why = refusal(st.restart_daemon("apply").await);
        assert!(why.contains("local_restart_enabled = false"), "{why}");
        // …the daemon's own restart does not.
        let plan = restart
            .arm_from_within("FR-96 P2b: replaced (0.4.1 -> 0.4.2)")
            .await
            .expect("armed");
        assert_eq!(plan.exit_code, 0, "the SCM's own respawn code");
        let record = std::fs::read_to_string(dir.join(RESTART_RECORD_FILE)).unwrap();
        assert!(record.contains("FR-96 P2b: replaced"), "{record}");
        assert_eq!(restart.accepted_exit_code(), Some(0));
        assert!(!*shutdown.borrow(), "armed, not yet committed");
        restart.commit();
        assert!(
            *shutdown.borrow(),
            "the commit starts the internal shutdown"
        );
        let why = restart.arm_from_within("again").await.expect_err("once");
        assert!(why.contains("already under way"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The loop bound is SHARED: a restart "Apply now" made binds the
    /// relaunched process's own restart too, through the one record.
    #[tokio::test]
    async fn a_self_decided_restart_shares_the_rate_limit_record() {
        let dir = restart_dir("self-ratelimit", true);
        let (st, _restart, _shutdown) = restart_state(&dir, Supervision::WindowsTask);
        assert!(matches!(
            st.restart_daemon("apply").await,
            Response::DaemonRestarting { .. }
        ));
        drop(st);
        let (_next, next_restart, next_shutdown) = restart_state(&dir, Supervision::WindowsTask);
        let why = next_restart
            .arm_from_within("FR-96 P2b: replaced")
            .await
            .expect_err("inside the window");
        assert!(
            why.contains("s ago") && why.contains("try again in"),
            "{why}"
        );
        assert!(!*next_shutdown.borrow());
        assert_eq!(next_restart.accepted_exit_code(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon built without the handle (older shapes, other tests) says it
    /// cannot restart, and `status` names the answering process.
    #[tokio::test]
    async fn restart_without_a_handle_is_unavailable_and_status_names_the_pid() {
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("nohandle"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        assert!(refusal(st.restart_daemon("x").await).contains("not available"));
        st.restart_commit(); // no handle: a no-op, not a panic
        let status = st.status();
        assert_eq!(status.pid, Some(std::process::id()));
        assert!(status.started_at_ms.is_some_and(|t| t > 0));
    }

    /// FR-92 — a supervised Mac's root daemon answers the keep-busy verbs with
    /// its GUI WORKER's state. The worker here says "running", which this
    /// process's own engine (never started in a test) cannot say: an answer
    /// from the daemon's own engine reads `on: false` and fails this. Field,
    /// 0.4.126: a root `roomler keep-busy off` answered "off" from the
    /// daemon's idle engine while the worker kept moving the pointer.
    #[tokio::test]
    async fn a_supervised_macs_daemon_answers_keep_busy_from_its_worker() {
        use crate::delegate::{DelegateFrame, DelegateHost, write_frame};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let host = DelegateHost::new();
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(4096);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let serving =
            tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        let greeting = lines.next_line().await.unwrap().expect("attached");
        assert!(greeting.contains("\"attached\""), "got {greeting}");
        // A ping answered: the daemon's frame loop, and its queue toward the
        // worker, are up.
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("\"pong\"")
        );

        let worker = tokio::spawn(async move {
            loop {
                let line = lines.next_line().await.unwrap().expect("a question");
                if let Ok(DelegateFrame::KeepBusyAsk { id, off }) = serde_json::from_str(&line) {
                    let info = tunnel_core::localapi::KeepBusyInfo {
                        available: true,
                        on: !off,
                        phase: if off { "off" } else { "running" }.into(),
                        pattern: "wander".into(),
                        set_by: Some("Alice".into()),
                        ..Default::default()
                    };
                    let told = DelegateFrame::KeepBusyTold {
                        id,
                        info: Box::new(info),
                    };
                    write_frame(&mut cwr, &told).await.unwrap();
                    if off {
                        return (lines, cwr);
                    }
                }
            }
        });

        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("keepbusy"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_keep_busy_worker(host.clone());

        match st.keep_busy_status().await {
            Response::KeepBusy(i) => assert_eq!(
                (i.on, i.phase.as_str(), i.set_by.as_deref()),
                (true, "running", Some("Alice")),
                "the status is the worker's"
            ),
            other => panic!("expected KeepBusy, got {other:?}"),
        }
        match st.keep_busy_off().await {
            Response::KeepBusy(i) => assert_eq!(
                (i.on, i.phase.as_str()),
                (false, "off"),
                "the worker was asked to stop, and said so"
            ),
            other => panic!("expected KeepBusy, got {other:?}"),
        }

        let (lines, cwr) = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("the fake worker answered both")
            .unwrap();
        drop(cwr);
        drop(lines);
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// FR-52 P2c — set → persist → reload → clear, against a real config file,
    /// and **the password is never on disk**.
    ///
    /// The last assertion is the one worth the test. Everything else here would
    /// still pass if `set_password` stored the plaintext beside the record, or
    /// if a future "cache the password to avoid re-deriving" optimisation landed
    /// — and a config file is exactly what gets copied into a support ticket,
    /// a backup, or a crash bundle. The gate's entire claim is that the password
    /// exists nowhere the server or a file copy can reach, so it is asserted
    /// here rather than trusted. (Falsified: leaking the plaintext into any
    /// other config field turns this red.)
    ///
    /// Only compiled with the credential stack: without it `set` is a refusal,
    /// which the wire test already covers.
    #[cfg(feature = "external-access")]
    #[tokio::test]
    async fn an_external_password_persists_and_never_lands_in_the_config_file() {
        // Built, not written — a scanner cannot tell a KDF input in a test from
        // a leaked credential, and it is right to stop the ones it sees.
        let password = format!("fr52-{}-not-a-credential-p2c", "roundtrip");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::config::save(&path, &crate::config::test_fixture()).unwrap();

        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "dev".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("extpw"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(path.clone(), Arc::new(tokio::sync::Mutex::new(())));

        // Nothing set yet.
        match st.external_password_status().await {
            Response::ExternalPassword(s) => {
                assert!(s.supported);
                assert!(!s.password_set);
                assert!(!s.enabled, "gate 3 is off by default");
            }
            other => panic!("expected ExternalPassword, got {other:?}"),
        }

        // A refused password must not touch the file — the same discipline
        // `set_device_name` has, and the reason the floor lives in the daemon.
        assert!(matches!(
            st.external_password_set(&Secret("short".into())).await,
            Response::Error { .. }
        ));
        assert!(
            crate::config::load(&path)
                .unwrap()
                .external_access_setup
                .is_none()
        );

        // Set it.
        match st.external_password_set(&Secret(password.clone())).await {
            Response::ExternalPassword(s) => assert!(s.password_set),
            other => panic!("expected ExternalPassword, got {other:?}"),
        }

        // It survives a reload — the daemon reads this file, not a snapshot.
        let stored = crate::config::load(&path).unwrap();
        let cred = crate::external_access::Credential {
            setup: stored.external_access_setup.clone().expect("setup"),
            verifier: stored.external_access_verifier.clone().expect("verifier"),
        };
        crate::external_access::parse(&cred).expect("the stored record must be readable back");
        assert!(
            !stored.external_access_enabled,
            "setting a password must not open gate 3"
        );

        // ⚠️ The plaintext is nowhere in the file. Checked against the RAW bytes,
        // not the parsed struct: a leak would most plausibly arrive as a new
        // field nobody thought to look at.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains(&password),
            "the password reached the config file on disk"
        );

        // Clear drops BOTH halves.
        match st.external_password_clear().await {
            Response::ExternalPassword(s) => assert!(!s.password_set),
            other => panic!("expected ExternalPassword, got {other:?}"),
        }
        let cleared = crate::config::load(&path).unwrap();
        assert!(cleared.external_access_setup.is_none(), "setup cleared");
        assert!(
            cleared.external_access_verifier.is_none(),
            "a surviving setup would be silently reused by the next set, reviving the OPAQUE \
             identity of a credential the operator believed destroyed"
        );
    }

    const BROWSERS_TENANT: &str = "66f0c0ffee00000000000a01";
    const BROWSERS_ORG: &str = "66f0c0ffee00000000000b02";

    /// #2092 — a daemon over `path`'s config, with the policy its offers are
    /// judged by.
    fn browsers_daemon(path: &std::path::Path) -> DaemonState {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let (_tx, rx) = watch::channel(view());
        DaemonState::new(
            "aid".into(),
            "dev".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("browsers"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        )
        .with_config_persist(path.to_path_buf(), lock.clone())
        .with_remote_config(crate::remote_config::RemoteConfigServices::new(
            path.to_path_buf(),
            lock,
            false,
            false,
        ))
    }

    fn browsers_info(answer: Response) -> TrustedBrowsersInfo {
        match answer {
            Response::TrustedBrowsers(info) => info,
            other => panic!("expected the browsers, got {other:?}"),
        }
    }

    /// #2092 — the list, a remove and the reset through the daemon, over both
    /// organizations it is in. The reset takes `enforce` back to `audit`, in
    /// the file and in force: over an empty list it would let nobody in. It
    /// takes a word this build does not know out of the config too: one that
    /// reads as `audit` here would otherwise be back with the newer build that
    /// wrote it, over the list this reset has just emptied.
    #[tokio::test]
    async fn the_browsers_are_listed_removed_and_reset_through_the_daemon() {
        for (word, reads_as) in [("enforce", "enforce"), ("later_word", "audit")] {
            listed_removed_and_reset(word, reads_as).await;
        }
    }

    async fn listed_removed_and_reset(word: &str, reads_as: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = BROWSERS_TENANT.into();
        cfg.orgs = vec![org_entry("acme", BROWSERS_ORG)];
        crate::config::save(&path, &cfg).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("peer_auth = \"audit\""), "{text}");
        std::fs::write(
            &path,
            text.replace("peer_auth = \"audit\"", &format!("peer_auth = \"{word}\"")),
        )
        .unwrap();

        let user = bson::oid::ObjectId::new();
        let met = |tenant: &str, key: &str| crate::peer_auth::met(&path, tenant, user, key);
        assert!(!met(BROWSERS_TENANT, "one"));
        assert!(!met(BROWSERS_TENANT, "two"));
        assert!(!met(BROWSERS_ORG, "one"));

        let st = browsers_daemon(&path);
        let live = st.remote_config.clone().unwrap();
        live.adopt_local(&crate::config::load(&path).unwrap());
        let list = browsers_info(st.trusted_browsers(BrowsersAsk::List).await);
        assert_eq!(list.policy, reads_as);
        assert_eq!(list.removed, None);
        assert_eq!(list.problems, Vec::<String>::new());
        let mut rows: Vec<_> = list
            .browsers
            .iter()
            .map(|b| (b.org.as_deref().unwrap_or("-"), b.key.as_str()))
            .collect();
        rows.sort_unstable();
        assert_eq!(
            rows,
            [("acme", "one"), ("primary", "one"), ("primary", "two")]
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(word), "a list writes nothing");

        let ask = BrowsersAsk::Remove { key: "one" };
        let left = browsers_info(st.trusted_browsers(ask).await);
        assert_eq!(left.removed, Some(2), "off both organizations' lists");
        assert_eq!(left.browsers.len(), 1);
        assert!(met(BROWSERS_TENANT, "two"));

        let empty = browsers_info(st.trusted_browsers(BrowsersAsk::Reset).await);
        assert_eq!(empty.removed, Some(1));
        assert_eq!(empty.browsers, Vec::new());
        assert_eq!(empty.policy, "audit");
        assert_eq!(empty.problems, Vec::<String>::new());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("peer_auth = \"audit\""), "{text}");
        assert!(!text.contains(word), "{text}");
        let copy = std::fs::read_to_string(crate::config::prev_path(&path)).unwrap();
        assert!(copy.contains("peer_auth = \"audit\""), "its last good copy");
        assert!(!copy.contains(word), "{copy}");
        assert_eq!(live.peer_auth_policy(), PeerAuthPolicy::Audit, "in force");
        assert!(!met(BROWSERS_TENANT, "two"), "met anew, in this process");
    }

    fn updated(answer: Response) -> tunnel_core::localapi::ConfigEntry {
        match answer {
            Response::ConfigUpdated { entry } => entry,
            other => panic!("expected ConfigUpdated, got {other:?}"),
        }
    }

    /// #2092 — `enforce` is taken only while it lets somebody in. Over an
    /// empty list, or one that cannot be read, it is refused and nothing
    /// changes, in the file or in force. Taken, it is in force at once, and the
    /// answer says what the person should know: an organization with no browser
    /// on the list, only one browser in all, and the ways in that ask for none.
    #[tokio::test]
    async fn enforce_is_taken_only_over_a_list_with_somebody_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = BROWSERS_TENANT.into();
        cfg.orgs = vec![org_entry("acme", BROWSERS_ORG)];
        cfg.exec_enabled = true;
        cfg.ssh_enabled = false;
        crate::config::save(&path, &cfg).unwrap();
        let st = browsers_daemon(&path);
        let live = st.remote_config.clone().unwrap();
        let on = || st.config_set("peer_auth", Some("enforce"));
        let stands = |policy| {
            assert_eq!(crate::config::load(&path).unwrap().peer_auth, policy);
            assert_eq!(live.peer_auth_policy(), policy);
        };

        let refused = |answer: Response, why: &str| match answer {
            Response::Error { message } => {
                assert!(message.contains(why), "{message}");
                assert!(message.contains("was not changed"), "{message}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        };

        // Windows does not read a list another account can change, so a file
        // this test writes there is no list, and not one it cannot read.
        #[cfg(unix)]
        {
            let list = dir.path().join("peer-auth");
            std::fs::create_dir_all(&list).unwrap();
            let list = list.join(format!("{BROWSERS_ORG}.controllers.json"));
            std::fs::write(&list, r#"{"version":2,"users":{}}"#).unwrap();
            refused(on().await, "could not be read");
            stands(PeerAuthPolicy::Audit);
            assert_eq!(crate::peer_auth::reset(&path, BROWSERS_ORG), Ok(None));
        }
        refused(on().await, "no browser is on");
        stands(PeerAuthPolicy::Audit);

        let user = bson::oid::ObjectId::new();
        crate::peer_auth::met(&path, BROWSERS_TENANT, user, "one");
        let notes = updated(on().await).notes;
        stands(PeerAuthPolicy::Enforce);
        for said in ["organization acme", "Only one browser", "exec_enabled"] {
            assert!(notes.iter().any(|n| n.contains(said)), "{said}: {notes:?}");
        }
        assert!(
            !notes.iter().any(|n| n.contains("ssh_enabled")),
            "{notes:?}"
        );
        let info = browsers_info(st.trusted_browsers(BrowsersAsk::List).await);
        assert_eq!((info.policy.as_str(), info.notes), ("enforce", notes));

        crate::peer_auth::met(&path, BROWSERS_ORG, user, "two");
        let notes = updated(on().await).notes;
        assert_eq!(notes.len(), 1, "two browsers, one each: {notes:?}");

        for key in ["one", "two"] {
            let ask = BrowsersAsk::Remove { key };
            browsers_info(st.trusted_browsers(ask).await);
        }
        let info = browsers_info(st.trusted_browsers(BrowsersAsk::List).await);
        assert_eq!(info.notes, [NOBODY_ON_THE_LIST]);
        assert_eq!(
            updated(st.config_set("peer_auth", None).await).notes.len(),
            0
        );
        stands(PeerAuthPolicy::Audit);
    }

    /// #2092 — a refused browser is shown with its person and organization,
    /// and goes on the list of that one by its whole key; a key nobody was
    /// refused with puts nobody on it.
    #[tokio::test]
    async fn a_refused_browser_is_shown_and_let_in_through_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = BROWSERS_TENANT.into();
        cfg.orgs = vec![org_entry("acme", BROWSERS_ORG)];
        crate::config::save(&path, &cfg).unwrap();
        let user = bson::oid::ObjectId::new();
        crate::peer_auth::turned_away(&path, BROWSERS_ORG, user, "theirs");
        let st = browsers_daemon(&path);

        let info = browsers_info(st.trusted_browsers(BrowsersAsk::List).await);
        assert_eq!((info.browsers.len(), info.added), (0, None));
        assert_eq!(info.refused.len(), 1);
        assert_eq!(info.refused[0].key, "theirs");
        assert_eq!(info.refused[0].org.as_deref(), Some("acme"));
        assert_eq!(info.refused[0].user_id, user.to_hex());

        for (key, added, left) in [("their", 0, 1), ("theirs", 1, 0), ("theirs", 0, 0)] {
            let ask = BrowsersAsk::Trust { key };
            let info = browsers_info(st.trusted_browsers(ask).await);
            assert_eq!((info.added, info.removed), (Some(added), None), "{key}");
            assert_eq!(info.refused.len(), left, "{key}");
        }
        let info = browsers_info(st.trusted_browsers(BrowsersAsk::List).await);
        assert_eq!(info.browsers.len(), 1);
        assert_eq!(info.browsers[0].org.as_deref(), Some("acme"));
    }

    /// #2092 — on a Mac `peer_auth` goes to the root half too, which judges the
    /// browsers of its own row: a two-row Mac's per-user half changes its own
    /// first and names a root half that did not follow. A one-row Mac's worker
    /// judges none: the root half's answer is the answer, its own file is not
    /// written, and its listing shows the root half's word.
    #[tokio::test]
    async fn on_a_mac_the_root_half_takes_the_word_on_browsers_too() {
        #[derive(Clone)]
        struct Hears {
            says: RootReply,
            heard: Arc<Mutex<Vec<Request>>>,
        }
        #[async_trait]
        impl crate::consent_relay::RootHalf for Hears {
            async fn ask(&self, req: &Request) -> RootReply {
                self.heard.lock().unwrap().push(req.clone());
                self.says.clone()
            }
        }
        let hears = |says: RootReply| Hears {
            says,
            heard: Arc::default(),
        };
        let answers = |answer: Response| RootReply::Answer(Box::new(answer));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = BROWSERS_TENANT.into();
        crate::config::save(&path, &cfg).unwrap();
        let mut theirs = cfg.clone();
        theirs.peer_auth = PeerAuthPolicy::Enforce;
        let entry = crate::config_surface::entry_for(&theirs, "peer_auth").unwrap();
        let took = answers(Response::ConfigUpdated {
            entry: entry.clone(),
        });

        let half = |root: &Hears| {
            browsers_daemon(&path)
                .with_macs_per_user_half(true)
                .with_root_half(Arc::new(root.clone()))
        };
        let root = hears(took.clone());
        let set = half(&root).config_set("peer_auth", Some("off")).await;
        assert_eq!(updated(set).notes, Vec::<String>::new());
        assert_eq!(*root.heard.lock().unwrap(), [peer_auth_set(Some("off"))]);
        for (says, said) in [
            (
                answers(Response::Error {
                    message: "peer_auth was not changed".into(),
                }),
                "it answered: peer_auth was not changed",
            ),
            (RootReply::NoAnswer("late".into()), "did not answer (late)"),
        ] {
            let set = half(&hears(says)).config_set("peer_auth", None).await;
            let notes = updated(set).notes;
            assert!(
                matches!(&notes[..], [one] if one.contains(said)),
                "{notes:?}"
            );
        }
        // This half refuses first, and then nobody is asked.
        let root = hears(took.clone());
        let set = half(&root).config_set("peer_auth", Some("enforce")).await;
        assert!(matches!(set, Response::Error { .. }), "{set:?}");
        let other = half(&root).config_set("overlay_quic", Some("true")).await;
        updated(other);
        assert!(root.heard.lock().unwrap().is_empty());

        let worker = |root: &Hears| {
            browsers_daemon(&path)
                .with_no_enrollment(true)
                .with_root_half(Arc::new(root.clone()))
        };
        let set = worker(&hears(took))
            .config_set("peer_auth", Some("enforce"))
            .await;
        assert_eq!(updated(set).value.as_deref(), Some("enforce"));
        let own = crate::config::load(&path).unwrap().peer_auth;
        assert_eq!(own, PeerAuthPolicy::Audit, "its own file is not written");
        let gone = worker(&hears(RootReply::Gone))
            .config_set("peer_auth", None)
            .await;
        assert!(matches!(gone, Response::Error { .. }), "{gone:?}");
        let root = hears(answers(Response::ConfigEntries(vec![entry])));
        match worker(&root).config_entries().await {
            Response::ConfigEntries(rows) => {
                let shown = rows.iter().find(|e| e.key == "peer_auth").unwrap();
                assert_eq!(shown.value.as_deref(), Some("enforce"));
                assert!(rows.len() > 1, "every other row is its own");
            }
            other => panic!("expected the listing, got {other:?}"),
        }
    }

    /// #2092 — a device whose person switched the check off keeps it off
    /// through a reset, and a reset changes no other setting.
    #[tokio::test]
    async fn a_reset_of_the_browsers_leaves_the_settings_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = BROWSERS_TENANT.into();
        cfg.peer_auth = PeerAuthPolicy::Off;
        cfg.exec_enabled = true;
        crate::config::save(&path, &cfg).unwrap();
        let st = browsers_daemon(&path);
        let info = browsers_info(st.trusted_browsers(BrowsersAsk::Reset).await);
        assert_eq!((info.policy.as_str(), info.removed), ("off", Some(0)));
        let after = crate::config::load(&path).unwrap();
        assert_eq!(after.peer_auth, PeerAuthPolicy::Off);
        assert!(after.exec_enabled);
        let live = st.remote_config.as_ref().unwrap();
        assert_eq!(live.peer_auth_policy(), PeerAuthPolicy::Off);
        assert!(
            !live.exec_enabled(),
            "a hand edit of another key waits for the next start"
        );
    }

    /// #2092 — on a Mac the ask goes to the root half too, and what came of
    /// it there is never lost: its browsers and its count are in the answer,
    /// and a root half that is too old, refuses or does not answer is named.
    /// So is one that is installed with nothing answering for this account: a
    /// reset that missed it is never a whole one. A one-row Mac's worker keeps
    /// no list, so the root half's answer is the answer, and none is an error.
    #[tokio::test]
    async fn on_a_mac_the_browsers_are_the_root_halfs_too() {
        struct Says(RootReply, bool);
        #[async_trait]
        impl crate::consent_relay::RootHalf for Says {
            async fn ask(&self, _req: &tunnel_core::localapi::Request) -> RootReply {
                self.0.clone()
            }
            fn installed(&self) -> bool {
                self.1
            }
        }
        let answers = |answer: Response| RootReply::Answer(Box::new(answer));
        let error = |message: &str| {
            answers(Response::Error {
                message: message.into(),
            })
        };
        let row = |key: &str, user: &str| TrustedBrowser {
            key: key.into(),
            user_id: user.into(),
            ..Default::default()
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.tenant_id = BROWSERS_TENANT.into();
        crate::config::save(&path, &cfg).unwrap();
        let user = bson::oid::ObjectId::new();
        let hex = user.to_hex();
        crate::peer_auth::met(&path, BROWSERS_TENANT, user, "both");

        let half_of = |root: RootReply, installed: bool| {
            browsers_daemon(&path)
                .with_macs_per_user_half(true)
                .with_root_half(Arc::new(Says(root, installed)))
        };
        let half = |root: RootReply| half_of(root, true);
        let theirs = answers(Response::TrustedBrowsers(TrustedBrowsersInfo {
            policy: "off".into(),
            browsers: vec![row("both", &hex), row("root's", &hex)],
            removed: Some(4),
            problems: vec!["its own".into()],
            refused: vec![RefusedBrowser {
                key: "knocked".into(),
                ..Default::default()
            }],
            added: Some(1),
            notes: vec!["one of its own".into()],
        }));
        let info = browsers_info(
            half(theirs.clone())
                .trusted_browsers(BrowsersAsk::List)
                .await,
        );
        let keys: Vec<_> = info.browsers.iter().map(|b| b.key.as_str()).collect();
        assert_eq!(keys, ["both", "root's"], "one row for a browser both know");
        assert_eq!(info.policy, "audit", "this half's");
        assert_eq!(info.problems.len(), 2, "{:?}", info.problems);
        assert!(info.problems[0].contains("`off`"), "{:?}", info.problems);
        assert_eq!(info.refused.len(), 1, "one the root half refused");
        assert_eq!(info.notes, ["one of its own"]);
        assert_eq!(info.added, None, "a list adds none");

        for (root, said) in [
            (error("bad request: unknown variant `x`"), "older"),
            (error("Nothing was read or changed"), "it answered: Nothing"),
            (RootReply::NoAnswer("none within 15s".into()), "none within"),
            (RootReply::Gone, "nothing answers for this account"),
        ] {
            let answer = half(root).trusted_browsers(BrowsersAsk::List).await;
            let info = browsers_info(answer);
            assert_eq!(info.browsers.len(), 1, "this half's stand");
            assert!(
                matches!(&info.problems[..], [one] if one.contains(said)),
                "{said}: {:?}",
                info.problems
            );
        }
        let alone = half_of(RootReply::Gone, false);
        let info = browsers_info(alone.trusted_browsers(BrowsersAsk::List).await);
        assert_eq!(info.problems, Vec::<String>::new());
        let both = half(theirs.clone());
        let info = browsers_info(both.trusted_browsers(BrowsersAsk::Reset).await);
        assert_eq!(info.removed, Some(5));
        assert_eq!(info.problems, ["its own"], "a policy that differs is none");

        // The root half is stopped: this half's list goes, and the answer says
        // that the other's did not. With no root half that is the whole of it.
        for (installed, said) in [(true, 1), (false, 0)] {
            assert!(!crate::peer_auth::met(
                &path,
                BROWSERS_TENANT,
                user,
                "again"
            ));
            let answer = half_of(RootReply::Gone, installed)
                .trusted_browsers(BrowsersAsk::Reset)
                .await;
            let info = browsers_info(answer);
            assert_eq!((info.browsers.len(), info.removed), (0, Some(1)));
            assert_eq!(info.problems.len(), said, "{:?}", info.problems);
        }
        let ask = BrowsersAsk::Trust { key: "knocked" };
        let info = browsers_info(half(theirs.clone()).trusted_browsers(ask).await);
        assert_eq!(info.added, Some(1), "the root half let it in");

        let worker = |root: RootReply| {
            browsers_daemon(&path)
                .with_no_enrollment(true)
                .with_root_half(Arc::new(Says(root, true)))
        };
        let info = browsers_info(worker(theirs).trusted_browsers(BrowsersAsk::Reset).await);
        assert_eq!((info.policy.as_str(), info.removed), ("off", Some(4)));
        for gone in [RootReply::Gone, RootReply::NoAnswer("late".into())] {
            let answer = worker(gone).trusted_browsers(BrowsersAsk::Reset).await;
            assert!(
                matches!(&answer, Response::Error { message } if message.contains("did not answer")),
                "{answer:?}"
            );
        }
    }

    /// FR-52 — a half-written record reports NOT set, and gate 4 never reports
    /// gate 3.
    ///
    /// The half-written case is not hypothetical bookkeeping: it is what a
    /// hand-edited config, a partial merge or a future writer that forgets one
    /// field produces. Reporting it as "set" would tell an operator the device
    /// is ready, and the failure would surface as an unexplained refusal at the
    /// moment someone outside the org is waiting on the phone.
    ///
    /// The last assertion is the one that would catch a "helpful" change: a set
    /// that also flipped `external_access_enabled` would admit outsiders at the
    /// instant the owner was still preparing to.
    #[test]
    fn a_half_written_password_record_reports_not_set() {
        let mut cfg = crate::config::test_fixture();
        assert!(!external_password_state(&cfg).password_set, "neither half");

        cfg.external_access_setup = Some("setup".into());
        assert!(
            !external_password_state(&cfg).password_set,
            "a setup without a verifier authenticates nobody"
        );

        cfg.external_access_setup = None;
        cfg.external_access_verifier = Some("verifier".into());
        assert!(
            !external_password_state(&cfg).password_set,
            "a verifier without its setup cannot be read back"
        );

        cfg.external_access_setup = Some("setup".into());
        let state = external_password_state(&cfg);
        assert!(state.password_set, "both halves");
        assert!(
            !state.enabled,
            "gate 4 must not report gate 3 — a stored password opens nothing on its own"
        );
    }

    /// #4876 — `Status` takes each `[[orgs]]` row's `credentials` from root's
    /// `rekey.json` as it is when `Status` is asked. Two rows whose loops
    /// carry the re-key, each loop's last look `current`: an entry recorded
    /// for `acme` reads `rekey_pending` at the next `Status`, and `beta`
    /// stays `current`. One read of the record a call, for both rows, made
    /// with the rows' lock let go; the primary's row carries no re-key and is
    /// not reported, as before.
    #[test]
    fn status_reads_a_recorded_rekey_at_once_with_one_read_a_call() {
        use crate::credential_rotation::{RecordReader, StatusCell};
        use crate::one_row::{RECORD_FORMAT, RekeyEntry, RekeyRecord, RekeyState};
        use tunnel_core::localapi::Credentials;

        let registry: OrgStatusRegistry = Arc::new(Mutex::new(Vec::new()));
        let file: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        // Each read: whether the rows' lock was free as it was made.
        let reads: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = {
            let (registry, file, reads) = (registry.clone(), file.clone(), reads.clone());
            RecordReader::new(move || {
                reads.lock().unwrap().push(registry.try_lock().is_ok());
                Ok(file.lock().unwrap().clone())
            })
        };
        let up = Arc::new(AtomicBool::new(true));
        let carried = |label: &str, tenant: &str| {
            let mut row = org_row(label, tenant, false, &up, 0);
            row.credentials = StatusCell::reading(reader.clone());
            // The loop's last look: nothing recorded.
            row.credentials.set(Some(Credentials::Current));
            row
        };
        registry.lock().unwrap().extend([
            org_row("primary", "t0", true, &up, 0),
            carried("acme", "t1"),
            carried("beta", "t2"),
        ]);
        let st = probed_state("rekey", &up, view(), Arc::new(|_: &str| true))
            .with_orgs(registry.clone());
        let words = || -> Vec<(String, Option<Credentials>)> {
            st.status()
                .orgs
                .into_iter()
                .map(|o| (o.label, o.credentials))
                .collect()
        };
        let word = |label: &str, word: Option<Credentials>| (label.to_string(), word);

        assert_eq!(
            words(),
            [
                word("primary", None),
                word("acme", Some(Credentials::Current)),
                word("beta", Some(Credentials::Current)),
            ]
        );
        assert_eq!(
            *reads.lock().unwrap(),
            [true],
            "one read, with the lock let go"
        );

        *file.lock().unwrap() = Some(
            serde_json::to_vec_pretty(&RekeyRecord {
                v: RECORD_FORMAT,
                entries: vec![RekeyEntry {
                    label: "acme".into(),
                    server_url: "https://example.invalid".into(),
                    tenant_id: "t1".into(),
                    agent_id: "agent-acme".into(),
                    from_gen: 0,
                    state: RekeyState::Pending,
                    rotation_key: None,
                    release: "test".into(),
                    at: "2026-12-05T00:00:00Z".into(),
                }],
            })
            .unwrap(),
        );
        assert_eq!(
            words(),
            [
                word("primary", None),
                word("acme", Some(Credentials::RekeyPending)),
                word("beta", Some(Credentials::Current)),
            ],
            "recorded while acme's loop is connected: at once"
        );
        assert_eq!(*reads.lock().unwrap(), [true, true], "one read a call");
    }

    /// #4947 (review R2) — a daemon's status says the IPv6 host switch its
    /// sessions and tunnel peers follow (`host_v6::switch_on`): the machine's,
    /// where this process heard its root half say one; else its own read. A
    /// two-row Mac's per-user half takes the root half's from here.
    #[tokio::test]
    async fn status_says_the_ipv6_host_switch_its_sessions_follow() {
        use tunnel_core::transport::host_v6::{note_machine_switch, switch_on};
        let _held = crate::person_socket::footprint_tests::MACHINE_SWITCH
            .lock()
            .await;
        let (_tx, rx) = watch::channel(view());
        let st = DaemonState::new(
            "aid".into(),
            "host".into(),
            DaemonMode::Service,
            None,
            Arc::new(AtomicBool::new(true)),
            rx,
            consent_broker("privileged"),
            None,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            empty_rtt_cache(),
        );
        for said in [Some(false), Some(true), None] {
            note_machine_switch(said);
            let s = st.status();
            assert_eq!(s.ice_host_ipv6, Some(switch_on()), "noted {said:?}");
            if said.is_some() {
                assert_eq!(s.ice_host_ipv6, said, "this process's own read is on");
            }
        }
        // Review F1-1: off wins. This process's own off stands under a root
        // half that says on, and its status says so.
        use tunnel_core::env::test_env;
        use tunnel_core::transport::webrtc_dc::IPV6_HOST_SWITCH;
        let _restore = test_env::Saved::cleared(IPV6_HOST_SWITCH);
        // SAFETY: every test that reads this suffix holds `MACHINE_SWITCH`.
        unsafe { test_env::set(IPV6_HOST_SWITCH, "0") };
        for said in [Some(true), Some(false), None] {
            note_machine_switch(said);
            assert_eq!(
                st.status().ice_host_ipv6,
                Some(false),
                "own off, noted {said:?}"
            );
        }
        note_machine_switch(None);
    }
}
