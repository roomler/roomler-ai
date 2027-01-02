// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `webrtc-dc-v1` transport — WebRTC SCTP DataChannels.
//!
//! [`TunnelPeer`] wraps an `RTCPeerConnection` and pre-negotiates a
//! fixed pool of 8 ordered + reliable DataChannels with deterministic
//! stream IDs (100, 102, 104, … 114). Each `roomler forward`
//! invocation owns one `TunnelPeer`; multiple concurrent TCP flows
//! multiplex onto the pool via [`crate::mux`]'s 4-byte `flow_id`
//! prefix. Per plan §"What changed from v1" #1 (DC-per-flow was wrong;
//! pool + framing is the v1 default).
//!
//! SCTP rwnd is set to 8 MiB via the vendored webrtc-0.12.0 fork's
//! `SettingEngine::set_sctp_max_receive_buffer_size`. Upstream
//! hardcodes 0 which falls back to a 1 MiB default and caps
//! single-stream DC throughput at ~80 Mbps on 100 ms RTT paths. Lock
//! the patch contract here so a future webrtc bump that drops the
//! setter is caught by `compile_with_sctp_rwnd_setter` below.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use webrtc::api::APIBuilder;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::ice::agent::agent_config::{IpFilterFn, ServerSocketBind, ServerWaits};
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

pub use super::host_v6::HostV6;

/// Number of pre-negotiated DataChannels per peer. Plan §"Performance
/// levers" #4 locks this at 8; the multiplex framing in `crate::mux`
/// fans many TCP flows onto these channels.
pub const POOL_SIZE: u8 = 8;

/// First SCTP stream id used by the pool. Subsequent channels use
/// the next even ids (102, 104, …). Even ids by webrtc-rs convention
/// for offerer-initiated streams.
pub const POOL_BASE_STREAM_ID: u16 = 100;

/// SCTP receive window advertised to the peer. 8 MiB lifts the
/// upstream 1 MiB cap that capped single-stream throughput at ~80
/// Mbps over 100 ms RTT. Locked here, enforced via the vendored
/// fork's SettingEngine setter.
pub const SCTP_RECV_BUFFER_BYTES: u32 = 8 * 1024 * 1024;

/// #5578 — how long the exit waits for a path before it asks its STUN servers and
/// its relays. It asks none where the client has answered one of its checks by
/// then. So a session that needs no server of the exit's opens as it does for an
/// exit without one, and the exit holds a place only where nothing else may carry
/// the session.
pub const EXIT_SERVER_WAITS: ServerWaits = ServerWaits {
    stun: Duration::from_secs(1),
    turn: Duration::from_secs(2),
};

/// #5063 — the largest SCTP packet a tunnel peer sends: 1,188 B, the whole
/// 4-byte words within what a 1,280 B IPv6 path carries through TURN, less the
/// IPv6 (40), UDP (8) and ChannelData (4) headers and what an AES-128-GCM DTLS
/// record adds (13 + 8 + 16), the first suite two of these peers offer.
/// webrtc-sctp's own is 1,228, and up to 20 more for a bundle: on such a path
/// every full packet is lost, and sent again at the same size, while the
/// handshakes and every small packet pass, so a forward opens and then hangs.
/// Each end sizes what it sends itself.
pub const SCTP_PACKET: u32 = (1_280 - (40 + 8 + 4) - (13 + 8 + 16)) & !3;

/// Why a peer's data path ended ([`TunnelPeer::watch_end`]). The words are the
/// exit's for the same two events (`agents/roomlerd/src/tunnel/reap.rs`), so
/// that the two ends' logs read alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerEnd {
    /// A channel of the pool closed. The pool's channels live and die with the
    /// SCTP association, so this is also how the association's end is heard,
    /// with ICE and DTLS still up.
    DcClosed,
    /// The peer connection failed: ICE gave the remote up (about 30 s of
    /// silence), or DTLS failed. Nothing restarts either here.
    PcFailed,
}

impl PeerEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            PeerEnd::DcClosed => "dc_closed",
            PeerEnd::PcFailed => "pc_failed",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PeerError {
    #[error("webrtc: {0}")]
    Webrtc(#[from] webrtc::Error),
    #[error("data channel pool incomplete: {0}/{1} channels open")]
    PoolIncomplete(u8, u8),
    #[error("invalid SDP: {0}")]
    InvalidSdp(String),
    #[error("invalid ICE candidate: {0}")]
    InvalidIceCandidate(String),
}

/// #4500 — confine a peer's ICE to loopback, for a test: host candidates on
/// 127.0.0.1 and ::1 only, and no mDNS socket (`QueryOnly`, webrtc-rs's
/// default, opens one on the multicast port). On Windows the first UDP bind a
/// program makes on an address other than loopback asks the person at the
/// machine whether to allow it, and cargo names each test binary after a
/// hash, so every new target dir is a new program and a new prompt
/// (docs/testing.md, "How tests bind"). The one helper the workspace's tests
/// build a webrtc-rs `SettingEngine` through. Production never calls it.
///
/// The sockets of webrtc-ice's server-reflexive and relay gathers, the one it
/// asks a STUN server from and its TURN client's, bind loopback too (#4549),
/// so a test's STUN or TURN server is one on loopback.
///
/// Not for an engine on a vnet: its addresses are virtual, so the filter
/// would leave it none. Turn the vnet's mDNS off instead.
pub fn confine_to_loopback(setting_engine: &mut SettingEngine) {
    setting_engine.set_ip_filter(Box::new(|ip| ip.is_loopback()));
    setting_engine.set_include_loopback_candidate(true);
    setting_engine.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    setting_engine.set_ice_server_socket_bind(ServerSocketBind::Loopback);
}

/// Where a [`TunnelPeer`] gathers its host candidates (#4500).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Gather {
    /// On every interface, as webrtc-rs gathers by default: production.
    #[default]
    AllInterfaces,
    /// On loopback only, through [`confine_to_loopback`]: a test's peer.
    LoopbackOnly,
}

/// One end of a tunnel peer connection. Owns the `RTCPeerConnection`
/// plus the pre-negotiated DC pool. Both offerer and answerer
/// construct identical peers — DCs are pre-negotiated by stream id
/// so SDP renegotiation isn't needed per flow.
pub struct TunnelPeer {
    pc: Arc<RTCPeerConnection>,
    dc_pool: Vec<Arc<RTCDataChannel>>,
}

impl TunnelPeer {
    /// Construct a peer with the standard 8-channel DC pool.
    /// Side-effects: builds an `APIBuilder` with `SettingEngine`
    /// configured for 8 MiB SCTP rwnd; allocates 8 negotiated DCs
    /// with deterministic stream ids. Gathers on every interface, except in
    /// this crate's own tests, whose peers gather on loopback (#4500).
    pub async fn new(ice_servers: Vec<RTCIceServer>) -> Result<Self, PeerError> {
        let gather = if cfg!(test) {
            Gather::LoopbackOnly
        } else {
            Gather::AllInterfaces
        };
        Self::new_with(ice_servers, gather).await
    }

    /// [`Self::new`], gathering where `gather` says: a test in another crate
    /// passes [`Gather::LoopbackOnly`] (#4500).
    pub async fn new_with(
        ice_servers: Vec<RTCIceServer>,
        gather: Gather,
    ) -> Result<Self, PeerError> {
        Self::over(Self::setting_engine(gather).await, ice_servers).await
    }

    /// The exit's peer: [`Self::new_with`], and it asks `ice_servers` only after
    /// [`EXIT_SERVER_WAITS`] (#5578).
    pub async fn new_exit(
        ice_servers: Vec<RTCIceServer>,
        gather: Gather,
    ) -> Result<Self, PeerError> {
        Self::over(Self::exit_engine(gather).await, ice_servers).await
    }

    /// [`Self::setting_engine`] for the exit.
    async fn exit_engine(gather: Gather) -> SettingEngine {
        let mut setting_engine = Self::setting_engine(gather).await;
        setting_engine.set_ice_server_waits(Some(EXIT_SERVER_WAITS));
        setting_engine
    }

    /// The engine of a tunnel peer. Apart from [`Self::over`], so that a cell
    /// can put this very engine on a virtual network and measure what it sends.
    async fn setting_engine(gather: Gather) -> SettingEngine {
        let mut setting_engine = SettingEngine::default();
        // The vendored fork's lock-in test guarantees this setter
        // round-trips. If the API ever drops, this line stops
        // compiling — caught at build time, not at runtime.
        setting_engine.set_sctp_max_receive_buffer_size(SCTP_RECV_BUFFER_BYTES);
        setting_engine.set_sctp_max_packet_size(SCTP_PACKET);
        // mDNS is a BROWSER privacy feature: Chrome hides its LAN host
        // candidates behind `.local` names so a page can't learn your private
        // IP. Both ends of a tunnel are our own agents exchanging real
        // addresses, so we neither publish nor need to resolve those — and
        // `MulticastDnsMode` defaults to `QueryOnly`, which still binds
        // `0.0.0.0:5353` per agent. Disabling it removes ~2/3 of the sockets
        // an agent holds (see the `Drop` impl for the leak this compounded)
        // and stops us contending for a port the OS resolver already owns on
        // Windows — the same unreliability `roomlerd`'s
        // `mdns_resolve` module exists to route around.
        setting_engine.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
        // #4947 — the IPv6 addresses Chrome would gather on, under the device's
        // switch ([`HostV6::now`], read once here). A test's peer is confined
        // to loopback instead.
        match gather {
            Gather::AllInterfaces => {
                if let Some(filter) = host_ip_filter(HostV6::now().await) {
                    setting_engine.set_ip_filter(filter);
                }
            }
            Gather::LoopbackOnly => confine_to_loopback(&mut setting_engine),
        }
        setting_engine
    }

    /// The peer and its pool of channels on `setting_engine`.
    async fn over(
        setting_engine: SettingEngine,
        ice_servers: Vec<RTCIceServer>,
    ) -> Result<Self, PeerError> {
        let api = APIBuilder::new()
            .with_setting_engine(setting_engine)
            .build();

        let config = RTCConfiguration {
            ice_servers,
            ..Default::default()
        };
        let pc = Arc::new(api.new_peer_connection(config).await?);

        let mut dc_pool = Vec::with_capacity(POOL_SIZE as usize);
        for idx in 0..POOL_SIZE {
            let stream_id = POOL_BASE_STREAM_ID + (idx as u16) * 2;
            let init = RTCDataChannelInit {
                ordered: Some(true),
                negotiated: Some(stream_id),
                ..Default::default()
            };
            let label = format!("tunnel-{idx}");
            let dc = pc.create_data_channel(&label, Some(init)).await?;
            dc_pool.push(dc);
        }

        Ok(Self { pc, dc_pool })
    }

    /// Access channel `idx` (0..POOL_SIZE). Returns `None` for
    /// out-of-range indexes so the caller can map a wire-side
    /// `dc_index` to a graceful reject.
    pub fn dc(&self, idx: u8) -> Option<Arc<RTCDataChannel>> {
        self.dc_pool.get(idx as usize).cloned()
    }

    /// Number of DCs in the pool. Always [`POOL_SIZE`] in v1; exposed
    /// so wire-level `rc:tunnel.opened.dc_pool_size` doesn't have to
    /// reach for the constant.
    pub fn pool_size(&self) -> u8 {
        POOL_SIZE
    }

    /// Borrow the underlying `RTCPeerConnection`. Useful for the WS
    /// handler that needs to wire `on_ice_candidate` callbacks to the
    /// signaling stream.
    pub fn peer_connection(&self) -> Arc<RTCPeerConnection> {
        Arc::clone(&self.pc)
    }

    /// Offerer side: generate the SDP offer + set as local
    /// description. Caller forwards the returned offer over the
    /// `rc:tunnel.open` / standard `rc:sdp.offer` wire path.
    pub async fn create_offer(&self) -> Result<RTCSessionDescription, PeerError> {
        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer.clone()).await?;
        Ok(offer)
    }

    /// Answerer side: install the remote offer + generate an answer
    /// + set as local description.
    pub async fn accept_offer(&self, offer_sdp: &str) -> Result<RTCSessionDescription, PeerError> {
        let offer = RTCSessionDescription::offer(offer_sdp.to_string())
            .map_err(|e| PeerError::InvalidSdp(e.to_string()))?;
        self.pc.set_remote_description(offer).await?;
        let answer = self.pc.create_answer(None).await?;
        self.pc.set_local_description(answer.clone()).await?;
        Ok(answer)
    }

    /// Offerer side: install the remote answer. Completes the SDP
    /// handshake; ICE candidate exchange continues in parallel.
    pub async fn accept_answer(&self, answer_sdp: &str) -> Result<(), PeerError> {
        let answer = RTCSessionDescription::answer(answer_sdp.to_string())
            .map_err(|e| PeerError::InvalidSdp(e.to_string()))?;
        self.pc.set_remote_description(answer).await?;
        Ok(())
    }

    /// Add a remote ICE candidate. `candidate_init_json` is the JSON
    /// blob the peer emitted via its `on_ice_candidate` callback
    /// (carried over the wire as `rc:ice.candidate`).
    pub async fn add_remote_ice_candidate(
        &self,
        candidate_init: RTCIceCandidateInit,
    ) -> Result<(), PeerError> {
        self.pc.add_ice_candidate(candidate_init).await?;
        Ok(())
    }

    /// Resolve once every DC in the pool reaches the `open` state.
    /// Useful in tests + the CLI's `diagnose` subcommand. Returns
    /// `PoolIncomplete` if any DC closes before all reach `open`.
    pub async fn wait_pool_open(&self) -> Result<(), PeerError> {
        let (tx, rx) = oneshot::channel::<()>();
        let tx = Arc::new(tokio::sync::Mutex::new(Some(tx)));
        let opened = Arc::new(std::sync::atomic::AtomicU8::new(0));
        for dc in &self.dc_pool {
            let opened = Arc::clone(&opened);
            let tx = Arc::clone(&tx);
            dc.on_open(Box::new(move || {
                let opened = Arc::clone(&opened);
                let tx = Arc::clone(&tx);
                Box::pin(async move {
                    let n = opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if n == POOL_SIZE
                        && let Some(tx) = tx.lock().await.take()
                    {
                        let _ = tx.send(());
                    }
                })
            }));
        }
        rx.await.map_err(|_| {
            PeerError::PoolIncomplete(opened.load(std::sync::atomic::Ordering::SeqCst), POOL_SIZE)
        })?;
        Ok(())
    }

    /// #5211 — hear the end of this peer's data path: the receiver holds the
    /// first cause, latched, and stays `None` while the peer serves. Call it
    /// before the handshake, so no channel opens unwatched. Not for a peer that
    /// installs its own handlers on the pool, as the exit's does: a channel and
    /// a peer connection hold one of each.
    ///
    /// `Disconnected` is not an end: ICE recovers from it by itself. This
    /// peer's own `close` is heard too (its channels close), so a caller that
    /// ends the session itself stops listening first. The handlers hold the
    /// sender alone, never the peer: a handler that held it would keep it.
    pub fn watch_end(&self) -> watch::Receiver<Option<PeerEnd>> {
        fn first(tx: &watch::Sender<Option<PeerEnd>>, end: PeerEnd) {
            tx.send_if_modified(|heard| {
                let news = heard.is_none();
                if news {
                    *heard = Some(end);
                }
                news
            });
        }
        let (tx, rx) = watch::channel(None);
        let tx = Arc::new(tx);
        for dc in &self.dc_pool {
            let tx = Arc::clone(&tx);
            dc.on_close(Box::new(move || {
                first(&tx, PeerEnd::DcClosed);
                Box::pin(async {})
            }));
        }
        self.pc
            .on_peer_connection_state_change(Box::new(move |state| {
                if state == RTCPeerConnectionState::Failed {
                    first(&tx, PeerEnd::PcFailed);
                }
                Box::pin(async {})
            }));
        rx
    }

    /// #5459 — since when ICE is connected, which is when the path to the other
    /// end is up. `None` before that, and again while ICE has lost the path. Call
    /// it before the handshake. The handler holds the sender alone, never the
    /// peer, as [`Self::watch_end`]'s do.
    pub fn watch_ice(&self) -> watch::Receiver<Option<Instant>> {
        let (tx, rx) = watch::channel(None);
        self.pc
            .on_ice_connection_state_change(Box::new(move |state| {
                let up = matches!(
                    state,
                    RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
                );
                tx.send_if_modified(|since| {
                    let news = up != since.is_some();
                    if news {
                        *since = up.then(Instant::now);
                    }
                    news
                });
                Box::pin(async {})
            }));
        rx
    }

    /// Convenience: send a small message on a specific DC. Caller
    /// retains responsibility for backpressure (see `crate::forward`
    /// for the watermark-driven pump that wraps this).
    pub async fn send(&self, dc_idx: u8, data: Bytes) -> Result<usize, PeerError> {
        let dc = self
            .dc(dc_idx)
            .ok_or_else(|| PeerError::PoolIncomplete(self.dc_pool.len() as u8, POOL_SIZE))?;
        let n = dc.send(&data).await?;
        Ok(n)
    }

    /// Has the peer connection reached the `connected` state? Used
    /// by the CLI's `diagnose` subcommand and by the WS handler to
    /// gate `TcpForwardRequest` until ICE finishes.
    pub fn is_connected(&self) -> bool {
        matches!(
            self.pc.connection_state(),
            RTCPeerConnectionState::Connected
        )
    }

    /// Forward `RTCIceCandidate` events from the local agent to the
    /// caller-provided async closure. Wire it to whatever signaling
    /// channel the WS handler exposes.
    pub fn on_local_ice_candidate<F>(&self, handler: F)
    where
        F: Fn(
                Option<RTCIceCandidate>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            + Send
            + Sync
            + 'static,
    {
        self.pc.on_ice_candidate(Box::new(move |c| handler(c)));
    }

    /// Release the peer connection and everything the ICE agent owns.
    ///
    /// **Dropping a `TunnelPeer` is not enough.** An `RTCPeerConnection`'s
    /// UDP sockets — one host candidate per local address, plus the
    /// webrtc-ice mDNS listener on `0.0.0.0:5353` — are owned by tasks the
    /// agent spawned, not by this struct, so they outlive the `Arc` and are
    /// only freed by `close()`. See the `Drop` impl below for what that cost
    /// in the field.
    ///
    /// Idempotent: webrtc-rs `close()` on an already-closed PC is a no-op,
    /// so the explicit call and the `Drop` net can both fire.
    pub async fn close(&self) {
        if let Err(e) = self.pc.close().await {
            tracing::debug!(%e, "tunnel peer close failed (already closed?)");
        }
    }
}

/// Field fix (2026-08-22) — **the peer connection MUST be closed, and Drop is
/// the only place every path funnels through.**
///
/// `TunnelPeer` is built inside `run_tunnel_session`, which has many `?`
/// early returns; a session that fails during ICE or the DC-pool wait never
/// reaches an explicit teardown. Nothing closed the PC on those paths, and
/// because the ICE agent's sockets belong to spawned tasks rather than to
/// this struct, dropping the `Arc` freed nothing.
///
/// Measured on devbox the day this was found: `roomlerd` held **15,446 UDP
/// sockets** after 12 h — 10,367 of them on `0.0.0.0:5353`, the rest one per
/// local address per leaked agent — which is the entire 16,384-port ephemeral
/// range. Every socket allocation on the host then failed with `WSAENOBUFS`,
/// so **the whole machine lost DNS** (`ping 1.1.1.1` fine, every name
/// unresolvable). With flows retrying at ~1 s backoff the observed rate was
/// ~1 socket/second, i.e. a host wedged in under five hours. The blast radius
/// is every application on the box, not just roomler.
///
/// `Drop` cannot await, so this spawns the close. Outside a runtime there is
/// nothing to spawn onto — that only happens in teardown paths where the
/// process is going away anyway, so the sockets die with it.
impl Drop for TunnelPeer {
    fn drop(&mut self) {
        let pc = Arc::clone(&self.pc);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = pc.close().await;
            });
        }
    }
}

/// #4947 (review S2) — the device's switch for host candidates on its IPv6
/// addresses, by suffix: `ROOMLERD_ICE_HOST_IPV6`, or the config key
/// `ice_host_ipv6`. On, the default, ICE gathers host candidates on the IPv6
/// addresses Chrome would gather on ([`HostV6`]), on every OS. Off, neither a
/// remote-desktop session (roomlerd's `RcOverlay::local_ip_filter`) nor a
/// tunnel peer ([`TunnelPeer::new_with`]) gathers one on an IPv6 address: what
/// a Windows agent offered before #4947. A server-reflexive or relay candidate
/// is not a host candidate, and the switch leaves both as they are. A Windows
/// service and a supervised Mac hand it on to their worker with the other
/// device switches ([`crate::env::LIVE_WORK_SWITCHES`]).
pub const IPV6_HOST_SWITCH: &str = "ICE_HOST_IPV6";

/// [`IPV6_HOST_SWITCH`] as this process reads it: an environment variable,
/// then the config key, then on.
pub fn ipv6_hosts() -> bool {
    crate::env::flag(IPV6_HOST_SWITCH, true)
}

/// The IP filter a tunnel peer gathers its host candidates through:
/// [`HostV6::keeps`], the same selection a remote-desktop session's filter
/// reads; none while [`HostV6::Unread`], as before (a failed read on Windows is
/// [`HostV6::UnreadNone`]: no IPv6 address). A tunnel peer has no other filter.
pub fn host_ip_filter(host_v6: HostV6) -> Option<IpFilterFn> {
    host_v6
        .filters()
        .then(|| Box::new(move |ip| host_v6.keeps(ip)) as IpFilterFn)
}

// Compile-time lock — if the vendored SCTP rwnd setter is ever
// removed (e.g. upstream bump), this call stops compiling and the
// build fails loud. Easier-to-grep than a runtime check.
#[allow(dead_code)]
fn compile_with_sctp_rwnd_setter() {
    let mut s = SettingEngine::default();
    s.set_sctp_max_receive_buffer_size(SCTP_RECV_BUFFER_BYTES);
}

// Compile-time invariants on the pool. Cross-referenced from the
// wire protocol (`ServerMsg::TunnelOpened.dc_pool_size: u8` and
// `sctp_rwnd_bytes: u32`). Renaming or shrinking these constants
// without updating the call sites listed below is a wire break.
const _: () = assert!(POOL_SIZE > 0, "pool must be non-empty");
const _: () = assert!(POOL_SIZE <= 64, "pool > 64 risks SCTP stream churn");
const _: () = {
    let highest = POOL_BASE_STREAM_ID + (POOL_SIZE as u16 - 1) * 2;
    assert!(highest < 1024, "high stream ids reserved for future media");
};
// If you change SCTP_RECV_BUFFER_BYTES, also update:
//   * crates/modules/network/src/tunnel.rs (sctp_rwnd_bytes in ServerMsg::TunnelOpened)
//   * crates/remote_control/src/signaling.rs comment block
//   * crates/vendored/webrtc/Cargo.toml patch notes
const _: () = assert!(SCTP_RECV_BUFFER_BYTES == 8 * 1024 * 1024);

/// A candidate of the other peer's, for a test that has no signalling. A peer refuses
/// one that comes before its remote description. In the daemon none does: each end's go
/// after its offer or its answer (#5224). Here each waits for the description.
#[cfg(test)]
pub(crate) async fn hand_over(to: &RTCPeerConnection, candidate: RTCIceCandidateInit) {
    while to.remote_description().await.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    if let Err(e) = to.add_ice_candidate(candidate).await {
        eprintln!("a candidate was refused: {e}");
    }
}

#[cfg(test)]
mod opening_tests;
#[cfg(test)]
mod packet_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Duration;
    use webrtc::data_channel::data_channel_message::DataChannelMessage;

    /// Two peers handshake locally without any signaling server,
    /// then verify (a) all 8 DCs reach `open` on the answerer side,
    /// (b) a ping sent from offerer.dc(3) is received on
    /// answerer.dc(3). Locks the pool-pre-negotiation contract: with
    /// `negotiated: Some(stream_id)` set identically on both ends,
    /// no extra DC creation messages are sent over SCTP.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_peer_handshake_opens_full_pool() {
        let offerer = TunnelPeer::new(vec![]).await.expect("offerer");
        let answerer = TunnelPeer::new(vec![]).await.expect("answerer");

        // ICE candidate forwarding (no real signaling — just bridge
        // the two peers directly through Arc-clones).
        let answerer_pc = answerer.peer_connection();
        offerer.on_local_ice_candidate(move |c| {
            let pc = Arc::clone(&answerer_pc);
            Box::pin(async move {
                if let Some(c) = c
                    && let Ok(init) = c.to_json()
                {
                    hand_over(&pc, init).await;
                }
            })
        });
        let offerer_pc = offerer.peer_connection();
        answerer.on_local_ice_candidate(move |c| {
            let pc = Arc::clone(&offerer_pc);
            Box::pin(async move {
                if let Some(c) = c
                    && let Ok(init) = c.to_json()
                {
                    hand_over(&pc, init).await;
                }
            })
        });

        // SDP exchange.
        let offer = offerer.create_offer().await.expect("create_offer");
        let answer = answerer
            .accept_offer(&offer.sdp)
            .await
            .expect("accept_offer");
        offerer
            .accept_answer(&answer.sdp)
            .await
            .expect("accept_answer");

        // Both sides should see all 8 DCs open. 30s (not 10s) so a loaded CI
        // runner — many loopback WebRTC/QUIC peer tests run concurrently, incl.
        // the rc.152 UDP echo tests — has headroom for ICE to complete; the
        // handshake takes <1s locally, so a real hang still fails fast enough.
        let off_wait = tokio::time::timeout(Duration::from_secs(30), offerer.wait_pool_open());
        let ans_wait = tokio::time::timeout(Duration::from_secs(30), answerer.wait_pool_open());
        let (a, b) = tokio::join!(off_wait, ans_wait);
        a.expect("offerer pool timeout")
            .expect("offerer pool error");
        b.expect("answerer pool timeout")
            .expect("answerer pool error");
    }

    /// #5211 — a remote that falls silent is heard as `pc_failed` when ICE
    /// gives it up, and not when the pair first reads `disconnected`, which a
    /// live remote crosses during a blip. ICE's two limits are cut from 5 and
    /// 25 s to 1 and 3 s.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_remote_is_heard_when_ice_fails_not_before() {
        let secs = Duration::from_secs;
        let mut engine = TunnelPeer::setting_engine(Gather::LoopbackOnly).await;
        engine.set_ice_timeouts(
            Some(secs(1)),
            Some(secs(3)),
            Some(Duration::from_millis(200)),
        );
        let client = TunnelPeer::over(engine, vec![]).await.unwrap();
        let mut ended = client.watch_end();
        let exit = TunnelPeer::new(vec![]).await.unwrap();
        for (from, to) in [(&client, &exit), (&exit, &client)] {
            let to = to.peer_connection();
            from.on_local_ice_candidate(move |c| {
                let to = Arc::clone(&to);
                Box::pin(async move {
                    if let Some(init) = c.and_then(|c| c.to_json().ok()) {
                        hand_over(&to, init).await;
                    }
                })
            });
        }
        let offer = client.create_offer().await.unwrap();
        let answer = exit.accept_offer(&offer.sdp).await.unwrap();
        client.accept_answer(&answer.sdp).await.unwrap();
        for peer in [&client, &exit] {
            tokio::time::timeout(secs(30), peer.wait_pool_open())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(*ended.borrow(), None, "nothing ends while the pair is up");

        // Its sockets go, without a word of DTLS or SCTP before.
        let silent_from = std::time::Instant::now();
        let dtls = exit.peer_connection().sctp().transport();
        dtls.ice_transport().stop().await.unwrap();

        let end = *tokio::time::timeout(secs(20), ended.wait_for(Option::is_some))
            .await
            .expect("a silent remote is heard")
            .expect("the peer holds the sender");
        let took = silent_from.elapsed();
        assert_eq!(end, Some(PeerEnd::PcFailed));
        assert!(took >= secs(2), "not at the first silence: {took:?}");
        client.close().await;
        exit.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ping_roundtrip_on_pooled_dc() {
        let offerer = TunnelPeer::new(vec![]).await.unwrap();
        let answerer = TunnelPeer::new(vec![]).await.unwrap();

        let answerer_pc = answerer.peer_connection();
        offerer.on_local_ice_candidate(move |c| {
            let pc = Arc::clone(&answerer_pc);
            Box::pin(async move {
                if let Some(c) = c
                    && let Ok(init) = c.to_json()
                {
                    hand_over(&pc, init).await;
                }
            })
        });
        let offerer_pc = offerer.peer_connection();
        answerer.on_local_ice_candidate(move |c| {
            let pc = Arc::clone(&offerer_pc);
            Box::pin(async move {
                if let Some(c) = c
                    && let Ok(init) = c.to_json()
                {
                    hand_over(&pc, init).await;
                }
            })
        });

        // Install a receive handler on dc(3) of the answerer BEFORE
        // the handshake completes — `on_message` survives the open
        // transition.
        let received = Arc::new(AtomicU8::new(0));
        let r2 = Arc::clone(&received);
        let ans_dc = answerer.dc(3).unwrap();
        ans_dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let r = Arc::clone(&r2);
            Box::pin(async move {
                assert_eq!(msg.data.as_ref(), b"ping");
                r.fetch_add(1, Ordering::SeqCst);
            })
        }));

        // SDP handshake.
        let offer = offerer.create_offer().await.unwrap();
        let answer = answerer.accept_offer(&offer.sdp).await.unwrap();
        offerer.accept_answer(&answer.sdp).await.unwrap();

        // Wait for pool open on both sides, then send.
        let _ = tokio::time::timeout(Duration::from_secs(30), offerer.wait_pool_open())
            .await
            .expect("offerer timeout");
        let _ = tokio::time::timeout(Duration::from_secs(30), answerer.wait_pool_open())
            .await
            .expect("answerer timeout");

        let off_dc = offerer.dc(3).unwrap();
        off_dc.send(&Bytes::from_static(b"ping")).await.unwrap();

        // Wait for receive (poll up to 5 s).
        for _ in 0..50 {
            if received.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            received.load(Ordering::SeqCst),
            1,
            "did not receive ping on answerer.dc(3) within 5s"
        );
    }

    // Pool size + stream id + rwnd constants now locked via
    // compile-time `const _: () = assert!(...)` at module level
    // (above). Runtime tests removed — they ran on every test
    // invocation but couldn't catch anything the compile-time
    // asserts don't catch first.
    #[tokio::test]
    async fn dc_idx_out_of_range_returns_none() {
        let peer = TunnelPeer::new(vec![]).await.unwrap();
        assert!(peer.dc(POOL_SIZE).is_none());
        assert!(peer.dc(POOL_SIZE + 1).is_none());
        assert!(peer.dc(0).is_some());
        assert!(peer.dc(POOL_SIZE - 1).is_some());
    }

    /// #4947 — the addresses webrtc-ice gathers host candidates on, as it
    /// reads them on Windows. webrtc-util 0.10.0 builds each IPv6 address of
    /// the OS's list from `in6_addr` read as eight native-endian 16-bit
    /// groups (`src/ifaces/ffi/windows/mod.rs:267`), so on Windows every
    /// group came out byte-reversed; the fork's `local_interfaces` puts each
    /// back, and gathers no link-local address
    /// (`crates/vendored/webrtc-ice/src/util/mod.rs`). Nothing here binds.
    #[cfg(windows)]
    mod windows_host_addresses {
        use std::collections::HashSet;
        use std::net::{IpAddr, SocketAddr};
        use std::sync::Arc;

        use webrtc::ice::agent::agent_config::IpFilterFn;
        use webrtc::ice::network_type::NetworkType;
        use webrtc::ice::util::local_interfaces;
        use webrtc::util::vnet::interface::Interface;
        use webrtc::util::vnet::net::Net;

        const BOTH: [NetworkType; 2] = [NetworkType::Udp4, NetworkType::Udp6];

        fn ip(s: &str) -> IpAddr {
            s.parse().expect("an address")
        }

        fn link_local_or_reversed(a: &IpAddr) -> bool {
            matches!(a, IpAddr::V6(v6)
                if v6.segments()[0] & 0xffc0 == 0xfe80 || v6.segments()[0] == 0x80fe)
        }

        /// Every check that does not hold, by name: one run shows them all.
        fn failed<const N: usize>(checks: [(bool, &'static str); N]) -> Vec<&'static str> {
            checks
                .into_iter()
                .filter(|(held, _)| !held)
                .map(|(_, what)| what)
                .collect()
        }

        /// The loopback pseudo-interface holds `::1` on every Windows host, so
        /// its bytes are known. Listed reversed it read `::100`, which is not
        /// loopback: the loopback rule let it through to a bind that failed
        /// with 10049 (WSAEADDRNOTAVAIL), as did every other IPv6 address,
        /// a link-local `fe80::…` listed as `80fe::…` among them.
        #[tokio::test]
        async fn the_os_list_holds_each_ipv6_address_as_the_host_does() {
            let net = Arc::new(Net::new(None));
            let with = local_interfaces(&net, &None, &None, &BOTH, true).await;
            let without = local_interfaces(&net, &None, &None, &BOTH, false).await;
            let failed = failed([
                (
                    with.contains(&ip("::1")),
                    "the IPv6 loopback is listed as ::1",
                ),
                (
                    !with.contains(&ip("::100")),
                    "nothing is listed byte-reversed: ::1 as ::100",
                ),
                (
                    with.contains(&ip("127.0.0.1")),
                    "the IPv4 loopback is listed as before",
                ),
                (
                    !without.iter().any(|a| a.is_loopback() || *a == ip("::100")),
                    "the loopback rule judges the address the host holds",
                ),
                (
                    !without.iter().any(link_local_or_reversed),
                    "no link-local address is gathered, in either byte order",
                ),
            ]);
            assert!(
                failed.is_empty(),
                "{failed:#?}\nwith loopback: {with:?}\nwithout: {without:?}"
            );
        }

        /// #4947 (review N3) — the same proof as `::1`'s, for each IPv6
        /// address this host has: `if-addrs` reads each `in6_addr` as its
        /// bytes (if-addrs 0.15.0 `src/sockaddr.rs:71`), and each address it
        /// reads is in the list ICE gathers from, none of them byte-reversed.
        /// One way only: if-addrs lists an address once its duplicate-address
        /// check is done, webrtc-util every address but a deprecated one, so a
        /// tentative address can be in the list and not in if-addrs' (and
        /// fails its bind with 10049, as before #4947).
        #[cfg(feature = "overlay")]
        #[tokio::test]
        async fn each_ipv6_address_the_host_holds_is_listed_as_it_holds_it() {
            let net = Arc::new(Net::new(None));
            let listed = local_interfaces(&net, &None, &None, &BOTH, true).await;
            let held: HashSet<IpAddr> = if_addrs::get_if_addrs()
                .expect("the host's addresses")
                .into_iter()
                .map(|i| i.ip())
                .filter(|a| a.is_ipv6() && !link_local_or_reversed(a))
                .collect();
            let reversed = |a: &IpAddr| match a {
                IpAddr::V6(v6) => IpAddr::V6(v6.segments().map(u16::swap_bytes).into()),
                v4 => *v4,
            };
            let missing: Vec<&IpAddr> = held.iter().filter(|a| !listed.contains(a)).collect();
            let swapped: Vec<&IpAddr> = listed
                .iter()
                .filter(|a| !held.contains(a) && held.contains(&reversed(a)))
                .collect();
            let failed = failed([
                (held.contains(&ip("::1")), "if-addrs reads the loopback ::1"),
                (missing.is_empty(), "each address the host holds is listed"),
                (swapped.is_empty(), "none is listed byte-reversed"),
            ]);
            // Counts, never the addresses: a CI log is public.
            assert!(
                failed.is_empty(),
                "{failed:#?}\n{} of {} held missing, {} listed reversed",
                missing.len(),
                held.len(),
                swapped.len()
            );
        }

        /// The overlay's own ULA, listed the way webrtc-util hands a Windows
        /// interface's addresses over, reaches the gather's address filter in
        /// its real form, so the footprint keeps it out. That is the rule a
        /// session's filter applies to an IPv6 address (`RcOverlay::keeps_local`
        /// reads `overlay_footprint::is_overlay_addr_now`). Every other address
        /// comes back as the host holds it, and with no filter, as a device
        /// that lets remote desktop ride the overlay has, so does the ULA.
        #[tokio::test]
        async fn the_overlay_ula_stays_out_of_the_host_addresses() {
            // Each as the OS's list hands it over, every group byte-reversed.
            let listed = [
                "72fd:6f6f:6c6d::4164:2204", // the overlay's fd72:6f6f:6d6c::6441:422
                "fd::100",                   // a home router's ULA, fd00::1
                "120:b80d::700",             // a global address, 2001:db8::7
            ];
            let addrs = listed
                .iter()
                .map(|a| Interface::convert(SocketAddr::new(ip(a), 0), None).expect("a /128"))
                .collect();
            let net = Arc::new(Net::Ifs(vec![Interface::new(String::new(), addrs)]));

            let off_the_mesh: IpFilterFn =
                Box::new(|a| !crate::overlay_footprint::is_overlay_addr_now(a));
            let got = local_interfaces(&net, &None, &Some(off_the_mesh), &BOTH, false).await;
            let unfiltered = local_interfaces(&net, &None, &None, &BOTH, false).await;
            let ula = ip("fd72:6f6f:6d6c::6441:422");
            let failed = failed([
                (
                    !got.contains(&ula) && !got.contains(&ip(listed[0])),
                    "the overlay's ULA is filtered out, in either byte order",
                ),
                (
                    got == HashSet::from([ip("fd00::1"), ip("2001:db8::7")]),
                    "every other address comes back as the host holds it",
                ),
                (
                    unfiltered.contains(&ula),
                    "with no filter the ULA comes back as the host holds it",
                ),
            ]);
            assert!(
                failed.is_empty(),
                "{failed:#?}\nfiltered: {got:?}\nunfiltered: {unfiltered:?}"
            );
        }
    }

    /// #4947 (review S2) — the tunnel peer's address filter under the device's
    /// IPv6 host switch. With the flags unread it filters nothing, as before,
    /// except on Windows, where a failed read offers no IPv6 address (review
    /// N5). Off, it keeps every IPv4 address, the overlay's own included, and
    /// no IPv6 one: a global, a ULA, the overlay's ULA, a Teredo address, the
    /// loopback. As Chrome, it keeps the selection's IPv6 addresses only. The
    /// switch's spelling is a device's setting, so it is locked here, and so
    /// is its default, read with no variable set. Review R2 and F1-1: an off
    /// wins from either side, a root half's over this process's own read and
    /// this process's over a root half's on, and a root half that said
    /// nothing leaves the own read; this is the only test that notes one, so
    /// nothing else races it.
    #[tokio::test]
    async fn the_ipv6_host_switch_decides_a_tunnel_peers_host_addresses() {
        use crate::env::test_env;
        let ip = |s: &str| -> std::net::IpAddr { s.parse().expect("an address") };
        let v4 = ["192.0.2.10", "100.64.0.29", "127.0.0.1"].map(ip);
        let v6 = [
            "2001:db8::7",
            "fd00::1",
            "fd72:6f6f:6d6c::6441:422",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "::1",
        ]
        .map(ip);
        let mut failed: Vec<String> = Vec::new();
        let mut check = |held: bool, what: String| {
            if !held {
                failed.push(what);
            }
        };
        check(
            host_ip_filter(HostV6::Unread).is_none(),
            "unread: a tunnel peer filters no address, as before".into(),
        );
        // Review N5: a read that fails offers no IPv6 host candidate on
        // Windows, what every Windows agent offered before #4947; on Linux and
        // macOS it filters nothing, what they offered before.
        match host_ip_filter(HostV6::from_read(true, || None)) {
            None => check(
                !cfg!(windows),
                "a failed read on Windows: a tunnel peer has a filter".into(),
            ),
            Some(keep) => {
                check(
                    cfg!(windows),
                    "a failed read off Windows: a tunnel peer filters nothing".into(),
                );
                for a in v4 {
                    check(keep(a), format!("a failed read: the IPv4 {a} is kept"));
                }
                for a in v6 {
                    check(
                        !keep(a),
                        format!("a failed read on Windows: the IPv6 {a} gets none"),
                    );
                }
            }
        }
        match host_ip_filter(HostV6::Off) {
            None => check(false, "off: a tunnel peer has a filter".into()),
            Some(keep) => {
                for a in v4 {
                    check(keep(a), format!("off: the IPv4 {a} is kept"));
                }
                for a in v6 {
                    check(
                        !keep(a),
                        format!("off: the IPv6 {a} gets no host candidate"),
                    );
                }
            }
        }
        // As Chrome: one global /64 holding a stable and a temporary address.
        use crate::transport::host_v6::{AdapterType, Listed, OsRead};
        let listed = |a: &str, temporary: bool| Listed {
            name: "eth0".into(),
            ip: a.parse().expect("an address"),
            prefix_len: 64,
            temporary,
            deprecated: false,
            kind: AdapterType::Ethernet,
        };
        let read = OsRead {
            listed: vec![listed("2001:db8::7", false), listed("2001:db8::99", true)],
            dropped: vec![],
        };
        match host_ip_filter(HostV6::from_read(true, || Some(read))) {
            None => check(false, "as Chrome: a tunnel peer has a filter".into()),
            Some(keep) => {
                check(
                    keep(ip("2001:db8::99")),
                    "as Chrome: the temporary address is kept".into(),
                );
                check(
                    !keep(ip("2001:db8::7")),
                    "as Chrome: the stable one beside it is not".into(),
                );
                for a in v4 {
                    check(keep(a), format!("as Chrome: the IPv4 {a} is kept"));
                }
            }
        }
        check(
            IPV6_HOST_SWITCH == "ICE_HOST_IPV6",
            "the switch is ROOMLERD_ICE_HOST_IPV6".into(),
        );
        // The only test that sets this suffix, so nothing else races it; a
        // peer another test builds meanwhile is confined to loopback, whose
        // filter replaces this one.
        let _restore = test_env::Saved::cleared(IPV6_HOST_SWITCH);
        check(ipv6_hosts(), "unset, IPv6 host candidates are on".into());
        // SAFETY: this is the only test that touches this suffix.
        unsafe { test_env::set(IPV6_HOST_SWITCH, "0") };
        check(
            !ipv6_hosts(),
            "ROOMLERD_ICE_HOST_IPV6=0 turns them off".into(),
        );
        check(
            HostV6::now().await == HostV6::Off,
            "=0: the read gives no IPv6 host candidate".into(),
        );
        use crate::transport::host_v6::{machine_switch, note_machine_switch, switch_on};
        // Review F1-1: off wins. An off this process reads stands under a
        // root half that says on, as the root half's off stands under its on.
        note_machine_switch(Some(true));
        check(
            machine_switch() == Some(true) && !switch_on(),
            "=0, the root half said on: this process's own off stands".into(),
        );
        check(
            HostV6::now().await == HostV6::Off,
            "=0, the root half said on: no IPv6 host candidate".into(),
        );
        note_machine_switch(Some(false));
        check(!switch_on(), "=0, the root half said off: off".into());
        note_machine_switch(None);
        check(
            machine_switch().is_none() && !switch_on(),
            "=0, a root half that said nothing: the own read".into(),
        );
        // SAFETY: as above.
        unsafe { test_env::set(IPV6_HOST_SWITCH, "1") };
        check(ipv6_hosts(), "=1 keeps them on".into());
        // Every OS the daemon ships on reads its flags (`host_v6::os_read`).
        let shipped = cfg!(any(windows, target_os = "linux", target_os = "macos"));
        if shipped {
            check(
                matches!(HostV6::now().await, HostV6::AsChrome(_)),
                "=1: the read selects as Chrome does on this OS".into(),
            );
        }
        note_machine_switch(Some(false));
        check(
            HostV6::now().await == HostV6::Off,
            "=1, the root half said off: no IPv6 host candidate".into(),
        );
        note_machine_switch(Some(true));
        check(switch_on(), "=1, the root half said on: on".into());
        note_machine_switch(None);
        check(
            switch_on() && (!shipped || matches!(HostV6::now().await, HostV6::AsChrome(_))),
            "=1, the root half's word gone: the own read again".into(),
        );
        assert!(failed.is_empty(), "{failed:#?}");
    }
}
