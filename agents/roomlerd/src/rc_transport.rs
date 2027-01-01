// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-101 P1 — the remote-desktop session's transport hardening.
//!
//! Three settings on every session's `SettingEngine`, each with its own way
//! back:
//!
//! | Setting | Default | Why | Undo |
//! |---|---|---|---|
//! | SRTP + SRTCP replay window | 64 | Pinned, not switched on. webrtc-srtp's `Session::new` already gives the remote context a 64-packet window when its config has none, so the agent's sessions refused replays before FR-101 too. Setting it here keeps it 64 should a release change that default | `ROOMLERD_SRTP_REPLAY_WINDOW=N` sizes it; `0` sets none, leaving the library's 64 |
//! | DTLS cipher suites | the two ECDHE-AES-128-GCM-SHA256 suites | webrtc-dtls' default list still offers ECDHE-AES-256-CBC-SHA. Every browser we support negotiates GCM | `ROOMLERD_DTLS_LEGACY_SUITES=1` |
//! | The data channels' SCTP packet (#5043, FR-167 D36) | [`SCTP_PACKET`], 1,188 B, counted as it marshals | webrtc-sctp's fixed 1,228 B packet is a 1,265 B DTLS record, 37 B over a 1,280 B IPv6 path through TURN: every full DATA packet is dropped there, and retransmitted at the same size | `rc_media_legacy=dc_packet` (pushable), never the environment ([`Policy::for_paths`]) |
//!
//! ⚠️ **No setting here switches replay protection off.** FR-101's P0
//! evidence said the agent ran without it. That read the fallback in
//! webrtc-srtp's `Context::new` (`srtp_no_replay_protection()`), which a
//! session never reaches: `Session::new` supplies the window first. FR-16 L0's
//! replay cells (`tests/l4_latency.rs`) replay a captured SRTCP PLI into a
//! live session. It is refused with this policy and with no window set, and
//! obeyed only with the protection disabled through the engine, which the
//! daemon never does.
//!
//! Only the remote-desktop peer reads this. A tunnel's peer builds its own
//! engine, with a packet of the same size (tunnel-core's `SCTP_PACKET`, #5063).

use tunnel_core::env::node_env;
use webrtc::api::setting_engine::SettingEngine;

use crate::media_paths::{MediaPath, MediaPaths};
use webrtc::dtls::cipher_suite::CipherSuiteId;

/// The replay window when nothing says otherwise: libwebrtc's default, and
/// the one webrtc-srtp's `Session::new` supplies when given none.
pub const DEFAULT_REPLAY_WINDOW: usize = 64;
/// The largest window an operator may ask for.
const MAX_REPLAY_WINDOW: usize = 4096;

/// The suites a session offers and accepts unless the legacy switch is on.
pub const GCM_SUITES: [CipherSuiteId; 2] = [
    CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256,
    CipherSuiteId::Tls_Ecdhe_Rsa_With_Aes_128_Gcm_Sha256,
];

/// #5043 — the smallest path a relayed session may ride: IPv6's minimum link
/// MTU, which every IPv6 path carries without fragmenting.
pub const SMALLEST_PATH: u32 = 1_280;
/// What that path spends on headers before the DTLS record: IPv6 (40), UDP
/// (8) and TURN's ChannelData header (4).
pub const PATH_HEADERS: u32 = 40 + 8 + 4;
/// What a DTLS 1.2 record under AES-128-GCM adds to its SCTP packet: the
/// record header (13), the explicit nonce (8) and the tag (16). Exact while
/// [`Policy::gcm_only`] holds; every browser negotiates GCM either way.
pub const DTLS_GCM_RECORD: u32 = 13 + 8 + 16;
/// The budget for one SCTP packet on that path: 1,191 B, libwebrtc's
/// `kSctpMtu` since M89 (webrtc:12495), and Firefox's since 113.
pub const SCTP_BUDGET: u32 = SMALLEST_PATH - PATH_HEADERS - DTLS_GCM_RECORD;
/// #5043, FR-167 D36 — the largest SCTP packet a session's data channels
/// send: an SCTP packet is whole 4-byte words, so the largest within
/// [`SCTP_BUDGET`] is 1,188 B, a full chunk of 1,160 B of data. webrtc-sctp
/// stores what it is given rounded the same way, so this is also what it
/// reports and what a T3 leaves the window at.
pub const SCTP_PACKET: u32 = SCTP_BUDGET & !3;

/// What one session's transport is hardened with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// SRTP and SRTCP replay window. 0 sets none, which leaves webrtc-srtp's
    /// session default, also 64: no value switches replay protection off.
    pub replay_window: usize,
    /// Restrict DTLS to [`GCM_SUITES`]; false = webrtc-dtls' default list.
    pub gcm_only: bool,
    /// #5043, FR-167 D36 — the largest SCTP packet the session's data
    /// channels send, [`SCTP_PACKET`], counted as it marshals. 0 sets none
    /// (webrtc-sctp's fixed 1,228 and its upstream count, byte for byte), and
    /// is what the default and the environment give: only the session's paths
    /// set it ([`Policy::for_paths`]), so the switch is the one road to it.
    pub sctp_packet: u32,
    /// #5424 — the session's data channels recover a lost packet by time
    /// (webrtc-sctp's `Config::loss_recovery`). False, what the default and
    /// the environment give, is webrtc-sctp's own recovery, byte for byte:
    /// only the session's paths set it ([`Policy::for_paths`]).
    pub sctp_recovery: bool,
    /// #5485 — once the path loses much, the session's data channels are
    /// spaced to a rate that follows the loss (webrtc-sctp's
    /// `Association::limit_by_loss`). As `sctp_recovery`, on which it
    /// stands: only the session's paths set it ([`Policy::for_paths`]).
    pub sctp_pace: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            replay_window: DEFAULT_REPLAY_WINDOW,
            gcm_only: true,
            sctp_packet: 0,
            sctp_recovery: false,
            sctp_pace: false,
        }
    }
}

fn truthy(v: &str) -> bool {
    let v = v.trim();
    v == "1"
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
        || v.eq_ignore_ascii_case("on")
}

impl Policy {
    /// The policy from the two knobs, as raw strings (`None` = unset). An
    /// unparseable window keeps the default.
    pub fn parse(replay_window: Option<&str>, legacy_suites: Option<&str>) -> Self {
        let replay_window = replay_window
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.min(MAX_REPLAY_WINDOW))
            .unwrap_or(DEFAULT_REPLAY_WINDOW);
        Self {
            replay_window,
            gcm_only: !legacy_suites.is_some_and(truthy),
            sctp_packet: 0,
            sctp_recovery: false,
            sctp_pace: false,
        }
    }

    /// The policy from `ROOMLERD_SRTP_REPLAY_WINDOW` and
    /// `ROOMLERD_DTLS_LEGACY_SUITES` (or their config fallbacks).
    pub fn from_env() -> Self {
        #[cfg(feature = "synthetic-frame-source")]
        if let Some(forced) = *TEST_OVERRIDE.lock().unwrap_or_else(|p| p.into_inner()) {
            return forced;
        }
        Self::parse(
            node_env("SRTP_REPLAY_WINDOW").as_deref(),
            node_env("DTLS_LEGACY_SUITES").as_deref(),
        )
    }

    /// FR-167 D36 (#5043) — the SCTP packet the session's paths give:
    /// [`SCTP_PACKET`] on `dc_packet`'s new code, none (webrtc-sctp's own) on
    /// its old (`rc_media_legacy=dc_packet`); #5424, and the loss recovery on
    /// `sctp_recovery`'s, webrtc-sctp's own on its old. Applied after [`Self::from_env`]
    /// and after a test's forced policy: both are their switches' alone.
    pub fn for_paths(mut self, paths: &MediaPaths) -> Self {
        self.sctp_packet = if paths.is_new(MediaPath::DcPacket) {
            SCTP_PACKET
        } else {
            0
        };
        self.sctp_recovery = paths.is_new(MediaPath::SctpRecovery);
        self.sctp_pace = paths.is_new(MediaPath::SctpPace);
        self
    }

    /// Apply it to a session's engine.
    pub fn apply(&self, setting: &mut SettingEngine) {
        if self.replay_window > 0 {
            setting.set_srtp_replay_protection_window(self.replay_window);
            setting.set_srtcp_replay_protection_window(self.replay_window);
        }
        if self.gcm_only {
            setting.set_dtls_cipher_suites(GCM_SUITES.to_vec());
        }
        if self.sctp_packet > 0 {
            setting.set_sctp_max_packet_size(self.sctp_packet);
        }
        if self.sctp_recovery {
            setting.set_sctp_loss_recovery(true);
        }
        if self.sctp_pace {
            setting.set_sctp_loss_limit(true);
        }
    }
}

/// FR-16 L0's cells set the policy per session in one test process, where
/// the environment cannot change under running threads (the pattern of
/// `rtp_playout::set_test_override`). `None` reads the environment.
/// Compiled only into the test-only `synthetic-frame-source` build.
#[cfg(feature = "synthetic-frame-source")]
static TEST_OVERRIDE: std::sync::Mutex<Option<Policy>> = std::sync::Mutex::new(None);

#[cfg(feature = "synthetic-frame-source")]
pub fn set_test_override(policy: Option<Policy>) {
    *TEST_OVERRIDE.lock().unwrap_or_else(|p| p.into_inner()) = policy;
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::srtp::context::Context;
    use webrtc::srtp::option::srtcp_replay_protection;
    use webrtc::srtp::protection_profile::ProtectionProfile;

    #[test]
    fn the_defaults_harden_and_the_knobs_undo_it() {
        assert_eq!(Policy::parse(None, None), Policy::default());
        assert_eq!(Policy::default().replay_window, 64);
        assert!(Policy::default().gcm_only);
        // Each switch undoes exactly its own setting.
        assert_eq!(Policy::parse(Some("0"), None).replay_window, 0);
        assert!(Policy::parse(Some("0"), None).gcm_only);
        assert!(!Policy::parse(None, Some("1")).gcm_only);
        assert_eq!(Policy::parse(None, Some("true")).replay_window, 64);
        assert!(
            Policy::parse(None, Some("0")).gcm_only,
            "0 is not 'legacy on'"
        );
    }

    #[test]
    fn the_sctp_packet_fits_the_smallest_relayed_path() {
        // #5043: libwebrtc's `kSctpMtu`, from the same sum, and the largest
        // whole-word packet within it.
        assert_eq!(SCTP_BUDGET, 1_191);
        assert_eq!(SCTP_PACKET, 1_188);
        assert_eq!(SCTP_PACKET % 4, 0);
        // The RED's path, from its own constant: the full packet's record fits.
        assert!(
            (SCTP_PACKET + DTLS_GCM_RECORD) as usize <= relayed_path_mtu::PATH_BUDGET,
            "{SCTP_PACKET} + {DTLS_GCM_RECORD} over {}",
            relayed_path_mtu::PATH_BUDGET
        );
        assert!(
            (1_228 + DTLS_GCM_RECORD) as usize > relayed_path_mtu::PATH_BUDGET,
            "webrtc-sctp's own packet does not"
        );
        assert_eq!(Policy::default().sctp_packet, 0, "only the paths set it");
        assert_eq!(
            Policy::parse(Some("0"), Some("1")).sctp_packet,
            0,
            "nor the env"
        );
    }

    /// FR-167 D36 — the session's paths give the packet, whatever the
    /// environment's policy or a test's forced one says: `dc_packet` new is
    /// [`SCTP_PACKET`], and `rc_media_legacy=dc_packet` sets none.
    #[test]
    fn the_paths_give_the_sctp_packet_and_legacy_sets_none() {
        use crate::media_paths::{Entries, parse, resolve};
        let default = MediaPaths::default();
        assert!(default.is_new(MediaPath::DcPacket), "on by default");
        let forced = Policy {
            sctp_packet: 1_228,
            ..Policy::default()
        };
        assert_eq!(forced.for_paths(&default).sctp_packet, SCTP_PACKET);
        let legacy = resolve(&parse(Some("dc_packet")), &Entries::default());
        assert!(!legacy.is_new(MediaPath::DcPacket));
        assert_eq!(forced.for_paths(&legacy).sctp_packet, 0);
        // It moves nothing else.
        let p = Policy::parse(Some("128"), Some("1")).for_paths(&legacy);
        assert_eq!((p.replay_window, p.gcm_only), (128, false));
    }

    /// #5424 — `sctp_recovery` is on by default and `rc_media_legacy` takes it
    /// away, each without touching the packet; the environment gives neither.
    #[test]
    fn the_paths_give_the_loss_recovery_and_legacy_takes_it_away() {
        use crate::media_paths::{Entries, parse, resolve};
        assert!(!Policy::default().sctp_recovery, "only the paths set it");
        let on = Policy::default().for_paths(&MediaPaths::default());
        assert!(on.sctp_recovery, "on by default");
        let legacy = resolve(&parse(Some("sctp_recovery")), &Entries::default());
        let off = on.for_paths(&legacy);
        assert!(!off.sctp_recovery);
        assert_eq!(off.sctp_packet, SCTP_PACKET);
        let old_packet = resolve(&parse(Some("dc_packet")), &Entries::default());
        assert!(on.for_paths(&old_packet).sctp_recovery);
    }

    /// #5485 — `sctp_pace` is on by default, `rc_media_legacy` takes it
    /// away alone, and without `sctp_recovery` it is off too.
    #[test]
    fn the_paths_give_the_limit_by_loss_and_legacy_takes_it_away() {
        use crate::media_paths::{Entries, parse, resolve};
        assert!(!Policy::default().sctp_pace, "only the paths set it");
        let on = Policy::default().for_paths(&MediaPaths::default());
        assert!(on.sctp_pace, "on by default");
        let off = |entry| on.for_paths(&resolve(&parse(Some(entry)), &Entries::default()));
        let alone = off("sctp_pace");
        assert!(!alone.sctp_pace && alone.sctp_recovery);
        let both = off("sctp_recovery");
        assert!(!both.sctp_pace && !both.sctp_recovery);
    }

    #[test]
    fn a_typo_never_switches_protection_off_and_a_huge_window_is_capped() {
        assert_eq!(Policy::parse(Some("sixty-four"), None).replay_window, 64);
        assert_eq!(Policy::parse(Some(""), None).replay_window, 64);
        assert_eq!(Policy::parse(Some(" 256 "), None).replay_window, 256);
        assert_eq!(
            Policy::parse(Some("1000000"), None).replay_window,
            MAX_REPLAY_WINDOW
        );
    }

    #[test]
    fn the_gcm_suites_are_exactly_the_two_aes_128_gcm_ones() {
        assert_eq!(GCM_SUITES.len(), 2);
        for s in GCM_SUITES {
            let name = s.to_string();
            assert!(name.contains("GCM"), "{name}");
            assert!(!name.contains("CBC"), "{name}");
        }
    }

    /// One SRTCP receiver context, with or without a replay window, keyed like
    /// its sender.
    fn rtcp_pair(window: Option<usize>) -> (Context, Context) {
        let key = [0x11u8; 16];
        let salt = [0x22u8; 14];
        let profile = ProtectionProfile::AeadAes128Gcm;
        let sender = Context::new(&key, &salt[..12], profile, None, None).unwrap();
        let receiver = Context::new(
            &key,
            &salt[..12],
            profile,
            None,
            window.map(srtcp_replay_protection),
        )
        .unwrap();
        (sender, receiver)
    }

    /// A minimal RTCP packet: a picture-loss indication.
    fn pli() -> Vec<u8> {
        use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
        use webrtc::util::marshal::Marshal;
        PictureLossIndication {
            sender_ssrc: 0x1234_5678,
            media_ssrc: 0x8765_4321,
        }
        .marshal()
        .unwrap()
        .to_vec()
    }

    #[test]
    fn a_context_without_a_window_decrypts_the_replay_so_a_refusal_is_the_windows() {
        // The negative control for the test below: the replay is well formed,
        // and only a window refuses it. NOT what a session ran with before
        // FR-101, as this test once claimed: `Session::new` supplies a
        // 64-packet window when its config has none, so this bare context is a
        // fallback no session reaches. FR-16 L0's replay cells prove that on a
        // live session (`tests/l4_latency.rs`).
        let (mut tx, mut rx) = rtcp_pair(None);
        let wire = tx.encrypt_rtcp(&pli()).unwrap();
        assert!(rx.decrypt_rtcp(&wire).is_ok());
        assert!(
            rx.decrypt_rtcp(&wire).is_ok(),
            "no window: the replay is accepted"
        );
    }

    #[test]
    fn with_the_window_the_replay_is_refused_and_fresh_packets_still_pass() {
        let (mut tx, mut rx) = rtcp_pair(Some(Policy::default().replay_window));
        let first = tx.encrypt_rtcp(&pli()).unwrap();
        assert!(rx.decrypt_rtcp(&first).is_ok());
        assert!(
            rx.decrypt_rtcp(&first).is_err(),
            "the window refuses the replay"
        );
        let second = tx.encrypt_rtcp(&pli()).unwrap();
        assert!(
            rx.decrypt_rtcp(&second).is_ok(),
            "a fresh packet still passes"
        );
    }

    /// #5043 — a session's data channel over the smallest path a relayed
    /// session may ride: a 1,280 B IPv6 path through TURN.
    ///
    /// The field's signature (attempts 4 and 5): DTLS, the SCTP association
    /// and the channels' DCEP all completed, the agent wrote one 80 kB key
    /// frame, and nothing reached the viewer for 4.8 to 11.5 s on the phone's
    /// TURN-over-UDP leg, while its TURN-over-TCP leg painted. A path that
    /// drops packets above its MTU looks exactly so: everything small passes,
    /// and every full SCTP DATA packet is lost, every time, because nothing
    /// in the agent's SCTP ever makes one smaller.
    ///
    /// The agent and the viewer are plain webrtc-rs peers on a vnet. The
    /// agent's engine carries this module's policy for the cell's paths, as
    /// `AgentPeer::new`'s does. The router drops every UDP datagram from the agent whose payload
    /// would not fit 1,280 B of IPv6 through TURN, and passes the rest.
    mod relayed_path_mtu {
        use std::net::IpAddr;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use bson::oid::ObjectId;
        use bytes::Bytes;
        use tokio::sync::Mutex;
        use webrtc::api::APIBuilder;
        use webrtc::data_channel::RTCDataChannel;
        use webrtc::data_channel::data_channel_message::DataChannelMessage;
        use webrtc::peer_connection::RTCPeerConnection;
        use webrtc::peer_connection::configuration::RTCConfiguration;
        use webrtc::util::vnet::chunk::Chunk;
        use webrtc::util::vnet::net::{Net, NetConfig};
        use webrtc::util::vnet::router::{Router, RouterConfig};

        use super::*;
        use crate::encode::aimd::Ladder;
        use crate::encode::governor::{GovernorFlags, RateGovernor};
        use crate::encode::thread::EncoderHandle;
        use crate::encode::thread::stand_in::Counting;
        use crate::media_delivery::DeliverySampler;
        use crate::media_paths::MediaPaths;
        use crate::test_net::vnet_setting_engine;

        const AGENT_IP: &str = "1.2.3.4";
        const VIEWER_IP: &str = "1.2.3.5";

        /// The largest UDP payload a 1,280 B IPv6 path carries through TURN:
        /// 1,280 less the IPv6 header (40), UDP (8) and TURN's ChannelData
        /// header (4). libwebrtc sizes its own SCTP packets to fit it
        /// (`kSctpMtu`, 1,191 B since M89, webrtc:12495: 1,228 less the DTLS
        /// record header, 13, and the AES-GCM nonce and tag, 24).
        pub(super) const PATH_BUDGET: usize = 1_280 - 40 - 8 - 4;
        /// About what attempt 4's pump handed its channel in its first
        /// second (79,835 B in 17 frames).
        const KEY_FRAME: usize = 80_000;
        /// The pump's message: 16 KiB at most.
        const MESSAGE: usize = 16 * 1024;
        /// A control message on a second channel: odd, so it is padded.
        const CHATTER: usize = 50;
        /// The viewer re-creates a session whose transport delivers nothing
        /// for about this long (`rcDecodeRestart.ts`).
        const VIEWER_BOUND: Duration = Duration::from_secs(10);
        /// A direct session's ceiling, well over what any of these cells sends.
        const CEILING: u32 = 50_000_000;

        /// What the path did with the agent's datagrams.
        #[derive(Default)]
        struct Path {
            /// `None`: every size passes.
            budget: Option<usize>,
            /// Once `lossy` is set, every n-th datagram that fits is lost:
            /// loss that is not the path's size, so that fast retransmit and
            /// T3 re-bundle what was in flight.
            lose_every: Option<u64>,
            lossy: AtomicBool,
            fitting: AtomicU64,
            /// Over the budget.
            dropped: AtomicU64,
            /// By `lose_every`.
            lost: AtomicU64,
            passed: AtomicU64,
            largest_passed: AtomicUsize,
            largest_dropped: AtomicUsize,
        }

        /// The agent's and the viewer's networks, joined by a router that
        /// holds each packet 20 ms and drops the agent's above `path.budget`.
        async fn wan(path: &Arc<Path>) -> (Arc<Mutex<Router>>, Arc<Net>, Arc<Net>) {
            let router = Arc::new(Mutex::new(
                Router::new(RouterConfig {
                    cidr: "1.2.3.0/24".to_owned(),
                    min_delay: Duration::from_millis(20),
                    ..Default::default()
                })
                .expect("router"),
            ));
            let tap = Arc::clone(path);
            let agent: IpAddr = AGENT_IP.parse().expect("ip");
            router
                .lock()
                .await
                .add_chunk_filter(Box::new(move |c: &(dyn Chunk + Send + Sync)| {
                    if c.get_source_ip() != agent || c.network() != "udp" {
                        return true;
                    }
                    let len = c.user_data().len();
                    if tap.budget.is_some_and(|budget| len > budget) {
                        tap.dropped.fetch_add(1, Ordering::SeqCst);
                        tap.largest_dropped.fetch_max(len, Ordering::SeqCst);
                        return false;
                    }
                    if tap.lossy.load(Ordering::SeqCst) {
                        let n = tap.fitting.fetch_add(1, Ordering::SeqCst) + 1;
                        if tap.lose_every.is_some_and(|every| n.is_multiple_of(every)) {
                            tap.lost.fetch_add(1, Ordering::SeqCst);
                            return false;
                        }
                    }
                    tap.passed.fetch_add(1, Ordering::SeqCst);
                    tap.largest_passed.fetch_max(len, Ordering::SeqCst);
                    true
                }))
                .await;
            let mut nets = Vec::new();
            for ip in [AGENT_IP, VIEWER_IP] {
                let net = Arc::new(Net::new(Some(NetConfig {
                    static_ips: vec![ip.to_owned()],
                    ..Default::default()
                })));
                let nic = net.get_nic().expect("nic");
                router
                    .lock()
                    .await
                    .add_net(Arc::clone(&nic))
                    .await
                    .expect("add");
                nic.lock()
                    .await
                    .set_router(Arc::clone(&router))
                    .await
                    .expect("router");
                nets.push(net);
            }
            router.lock().await.start().await.expect("start");
            let viewer = nets.pop().expect("viewer net");
            let agent = nets.pop().expect("agent net");
            (router, agent, viewer)
        }

        /// A peer on `net`; the agent's carries the session policy.
        async fn peer(net: Arc<Net>, policy: Option<Policy>) -> Arc<RTCPeerConnection> {
            let mut setting = vnet_setting_engine();
            if let Some(policy) = policy {
                policy.apply(&mut setting);
            }
            setting.set_vnet(Some(net));
            let api = APIBuilder::new().with_setting_engine(setting).build();
            Arc::new(
                api.new_peer_connection(RTCConfiguration::default())
                    .await
                    .expect("peer"),
            )
        }

        /// The viewer offers with its data channels, as the browser does, and
        /// the agent answers. Returns the agent's end of each channel, in
        /// `labels`' order, once all are open, and the bytes each of the
        /// viewer's ends received.
        async fn connect(
            viewer: &Arc<RTCPeerConnection>,
            agent: &Arc<RTCPeerConnection>,
            labels: &[&str],
        ) -> (Vec<Arc<RTCDataChannel>>, Vec<Arc<AtomicU64>>) {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Arc<RTCDataChannel>>(labels.len());
            agent.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
                let tx = tx.clone();
                Box::pin(async move {
                    let opened = Arc::clone(&dc);
                    dc.on_open(Box::new(move || {
                        Box::pin(async move {
                            let _ = tx.send(opened).await;
                        })
                    }));
                })
            }));
            let mut received = Vec::new();
            for label in labels {
                let viewer_end = viewer
                    .create_data_channel(label, None)
                    .await
                    .expect("data channel");
                let count = Arc::new(AtomicU64::new(0));
                let counted = Arc::clone(&count);
                viewer_end.on_message(Box::new(move |msg: DataChannelMessage| {
                    counted.fetch_add(msg.data.len() as u64, Ordering::SeqCst);
                    Box::pin(async {})
                }));
                received.push(count);
            }
            let offer = viewer.create_offer(None).await.expect("offer");
            let mut gathered = viewer.gathering_complete_promise().await;
            viewer
                .set_local_description(offer)
                .await
                .expect("offer set");
            let _ = gathered.recv().await;
            let offer = viewer.local_description().await.expect("offer");
            agent.set_remote_description(offer).await.expect("offer in");
            let answer = agent.create_answer(None).await.expect("answer");
            let mut gathered = agent.gathering_complete_promise().await;
            agent
                .set_local_description(answer)
                .await
                .expect("answer set");
            let _ = gathered.recv().await;
            let answer = agent.local_description().await.expect("answer");
            viewer
                .set_remote_description(answer)
                .await
                .expect("answer in");
            let mut opened = Vec::new();
            while opened.len() < labels.len() {
                let dc = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .expect("the channels open: every handshake packet fits the path")
                    .expect("channel");
                opened.push(dc);
            }
            let ends = labels
                .iter()
                .map(|label| {
                    opened
                        .iter()
                        .find(|dc| dc.label() == *label)
                        .cloned()
                        .expect("each label opens once")
                })
                .collect();
            (ends, received)
        }

        /// One session's send over a path.
        struct Cell {
            budget: Option<usize>,
            /// The agent's paths: its SCTP packet comes from them, as at a
            /// session's open (`Policy::for_paths`).
            paths: MediaPaths,
            lose_every: Option<u64>,
            /// Key frames, each [`KEY_FRAME`] B in messages of `message` B.
            frames: usize,
            message: usize,
            /// A [`CHATTER`] B message on a second channel of the same
            /// association after each video message.
            chatter: bool,
            bound: Duration,
            /// #5485 — whether the path is a relay's, as the pump says at each
            /// frame; `None`: the session has no pump of its own.
            relayed: Option<bool>,
        }

        impl Cell {
            /// One key frame on one channel, held to the viewer's bound.
            fn key_frame(budget: Option<usize>, paths: MediaPaths) -> Self {
                Self {
                    budget,
                    paths,
                    lose_every: None,
                    frames: 1,
                    message: MESSAGE,
                    chatter: false,
                    bound: VIEWER_BOUND,
                    relayed: Some(false),
                }
            }
        }

        /// What the viewer held and what the path saw.
        struct Run {
            /// How long the viewer took to hold all of it (`None`: not within
            /// the cell's bound).
            held: Option<Duration>,
            received: u64,
            dropped: u64,
            lost: u64,
            largest_passed: usize,
            largest_dropped: usize,
            /// The agent association's fast retransmits (FR-148 P0's gauges).
            fast_retransmits: u64,
            /// #5424 — whether it recovers by time, and the losses it found so
            /// and the probes it sent.
            recovery: Option<(bool, u64, u64)>,
            /// #5485 — whether it has a limit by loss, and the ceiling the
            /// pump's own step gave a governor at [`CEILING`]: the first one
            /// under it, else the last.
            limit: Option<bool>,
            starts: u64,
            ceiling: u32,
            seen: String,
        }

        /// The cell's session: the agent writes everything at once, as the
        /// pump hands a key frame's messages to its channel, and the viewer
        /// counts what arrives.
        async fn run(cell: Cell) -> Run {
            let path = Arc::new(Path {
                budget: cell.budget,
                lose_every: cell.lose_every,
                ..Default::default()
            });
            let (router, agent_net, viewer_net) = wan(&path).await;
            let policy = Policy::default().for_paths(&cell.paths);
            let agent = peer(agent_net, Some(policy)).await;
            let viewer = peer(viewer_net, None).await;
            let labels: &[&str] = if cell.chatter {
                &["video", "control"]
            } else {
                &["video"]
            };
            let (ends, received) = connect(&viewer, &agent, labels).await;
            path.lossy.store(true, Ordering::SeqCst);
            // #5485 — what the pump does at each frame, from its first on.
            let mut delivery = DeliverySampler::new(true);
            let t0 = Instant::now();
            let mut governor = RateGovernor::new(30, 2, GovernorFlags::default(), 0, None, t0);
            let encoder = EncoderHandle::Inline(Counting {
                ladder: Some(Ladder::Legacy),
                ..Default::default()
            });
            let mut frame = || {
                if let Some(relayed) = cell.relayed {
                    delivery.on_frame(&agent, &mut governor, Some(&encoder));
                    delivery.gate(&agent, &mut governor, ObjectId::new(), relayed, false);
                }
                governor.ceiling_for(CEILING, false)
            };
            let mut ceiling = frame();
            let mut sent = 0u64;
            for _ in 0..cell.frames {
                let mut left = KEY_FRAME;
                while left > 0 {
                    let n = left.min(cell.message);
                    ends[0]
                        .send(&Bytes::from(vec![0x4b; n]))
                        .await
                        .expect("the agent writes");
                    sent += n as u64;
                    left -= n;
                    if let Some(control) = ends.get(1) {
                        control
                            .send(&Bytes::from(vec![0x63; CHATTER]))
                            .await
                            .expect("the agent writes");
                        sent += CHATTER as u64;
                    }
                }
            }
            let total = || {
                received
                    .iter()
                    .map(|r| r.load(Ordering::SeqCst))
                    .sum::<u64>()
            };
            let held = loop {
                if ceiling == CEILING {
                    ceiling = frame();
                }
                if total() >= sent {
                    break Some(t0.elapsed());
                }
                if t0.elapsed() >= cell.bound {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            // The association's slot can be held for a moment: its gauges
            // answer `None` then, so look again before the peers close.
            let mut gauges = None;
            for _ in 0..100 {
                gauges = agent.sctp().gauges().map(|g| g.peek());
                if gauges.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (fast_retransmits, t3_expiries) =
                gauges.map_or((0, 0), |g| (g.fast_retransmits, g.t3_expiries));

            let run = Run {
                held,
                received: total(),
                dropped: path.dropped.load(Ordering::SeqCst),
                lost: path.lost.load(Ordering::SeqCst),
                largest_passed: path.largest_passed.load(Ordering::SeqCst),
                largest_dropped: path.largest_dropped.load(Ordering::SeqCst),
                fast_retransmits,
                recovery: gauges.map(|g| (g.loss_recovery, g.lost_by_time, g.probes)),
                limit: gauges.map(|g| g.limit.is_some()),
                starts: gauges.and_then(|g| g.limit).map_or(0, |l| l.starts),
                ceiling,
                seen: format!(
                    "the viewer held {} of {sent} B in {held:?}; the path passed {} of the \
                     agent's datagrams (largest {} B), dropped {} over its size (largest {} B) \
                     and lost {}, budget {:?}, sctp_packet {}; the agent's association made \
                     {fast_retransmits} fast retransmits and {t3_expiries} T3 expiries \
                     (gauges read: {})",
                    total(),
                    path.passed.load(Ordering::SeqCst),
                    path.largest_passed.load(Ordering::SeqCst),
                    path.dropped.load(Ordering::SeqCst),
                    path.largest_dropped.load(Ordering::SeqCst),
                    path.lost.load(Ordering::SeqCst),
                    cell.budget,
                    policy.sctp_packet,
                    gauges.is_some(),
                ),
            };
            // A peer must be closed: dropping it frees nothing.
            let _ = agent.close().await;
            let _ = viewer.close().await;
            let _ = router.lock().await.stop().await;
            run
        }

        /// #5043's RED: a session's data channel carries its first key frame
        /// across a 1,280 B IPv6 path through TURN within the viewer's bound.
        ///
        /// On master it does not. The vendored SCTP's packet is fixed at
        /// `INITIAL_MTU = 1228` (`association/mod.rs:62`), set once in the
        /// constructor and never again, so a full DATA packet is a 1,265 B
        /// DTLS record: 37 B over the path's 1,228. Every one is dropped and
        /// retransmitted at the same size, while the handshake, the DCEP and
        /// the SACKs, all small, pass.
        ///
        /// FR-167 D36: with `dc_packet` new, as by default, it does, and the
        /// path drops nothing: no datagram of the agent's is over its size.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_first_key_frame_crosses_a_1280_byte_relayed_path() {
            let run = run(Cell::key_frame(Some(PATH_BUDGET), MediaPaths::default())).await;
            assert!(
                run.held.is_some(),
                "the first key frame did not cross a 1,280 B relayed path within {VIEWER_BOUND:?}: \
                 {}",
                run.seen
            );
            assert_eq!(run.dropped, 0, "{}", run.seen);
            assert!(run.largest_passed <= PATH_BUDGET, "{}", run.seen);
        }

        /// The kept negative control, and the switch's proof:
        /// `rc_media_legacy=dc_packet` is webrtc-sctp's own packet, so the same
        /// path holds the viewer at 0 B, as on master, and every DATA packet it
        /// drops is a full 1,228 B one.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn legacy_dc_packet_sends_the_old_packet_which_the_path_drops() {
            use crate::media_paths::{Entries, parse, resolve};
            let legacy = resolve(&parse(Some("dc_packet")), &Entries::default());
            let run = run(Cell::key_frame(Some(PATH_BUDGET), legacy)).await;
            assert!(
                run.held.is_none() && run.received == 0,
                "the old packet crossed: {}",
                run.seen
            );
            assert!(run.dropped > 0, "{}", run.seen);
            assert_eq!(
                run.largest_dropped,
                (1_228 + DTLS_GCM_RECORD) as usize,
                "{}",
                run.seen
            );
        }

        /// Review M2 — a second channel on the same association writes a
        /// small message after each video message, whose last chunk is 1,100
        /// B, the pair that upstream's count bundles past the packet
        /// (1,100 + 50 B marshal to 1,196), and the path loses one datagram
        /// in 40 that fits, so fast retransmit and T3 re-bundle what was in
        /// flight: the agent association's own count shows that fast
        /// retransmit ran. Every byte of both channels arrives, and no
        /// datagram of the agent's is over the path's size.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_second_channel_and_loss_keep_every_packet_within_the_path() {
            let full = (SCTP_PACKET - 28) as usize;
            let run = run(Cell {
                budget: Some(PATH_BUDGET),
                paths: MediaPaths::default(),
                lose_every: Some(40),
                frames: 5,
                message: 13 * full + 1_100,
                chatter: true,
                bound: Duration::from_secs(30),
                relayed: Some(false),
            })
            .await;
            assert!(run.held.is_some(), "{}", run.seen);
            assert!(run.lost > 0, "the loss ran: {}", run.seen);
            assert!(
                run.fast_retransmits > 0,
                "fast retransmit re-sent under the size: {}",
                run.seen
            );
            assert_eq!(run.dropped, 0, "{}", run.seen);
            assert!(run.largest_passed <= PATH_BUDGET, "{}", run.seen);
        }

        /// #5424 — the switch, on a session's own association under loss: by
        /// default it finds what the path lost by time; with
        /// `rc_media_legacy=sctp_recovery` it is webrtc-sctp's own, which
        /// counts misses, as on master. What that one sends, byte for byte, is
        /// webrtc-sctp's to hold: the two digests in its `deadline_test.rs`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn legacy_sctp_recovery_leaves_the_association_its_own_recovery() {
            use crate::media_paths::{Entries, parse, resolve};
            let lossy = |paths| Cell {
                budget: Some(PATH_BUDGET),
                paths,
                lose_every: Some(20),
                frames: 5,
                message: 16 * 1_024,
                chatter: false,
                bound: Duration::from_secs(30),
                relayed: Some(false),
            };
            let new = run(lossy(MediaPaths::default())).await;
            assert!(new.held.is_some() && new.lost > 0, "{}", new.seen);
            assert!(
                new.recovery
                    .is_some_and(|(on, by_time, _)| on && by_time > 0),
                "{:?}: {}",
                new.recovery,
                new.seen
            );
            let legacy = resolve(&parse(Some("sctp_recovery")), &Entries::default());
            let old = run(lossy(legacy)).await;
            assert!(old.held.is_some() && old.lost > 0, "{}", old.seen);
            assert_eq!(old.recovery, Some((false, 0, 0)), "{}", old.seen);
        }

        /// #5485 — the switch and the pump's step, on a session's own
        /// association that loses a fifth: by default the limit starts, and
        /// the ceiling goes under it; with `rc_media_legacy=sctp_pace` there
        /// is none, and the ceiling stands.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_session_that_loses_much_is_limited_and_its_ceiling_follows() {
            use crate::media_paths::{Entries, parse, resolve};
            let lossy = |paths| Cell {
                budget: Some(PATH_BUDGET),
                paths,
                lose_every: Some(5),
                frames: 5,
                message: 16 * 1_024,
                chatter: false,
                bound: Duration::from_secs(30),
                relayed: Some(false),
            };
            let new = run(lossy(MediaPaths::default())).await;
            assert_eq!(new.limit, Some(true), "{}", new.seen);
            assert!(new.ceiling < CEILING, "{}", new.seen);
            let rungs = Ladder::Legacy.rungs();
            assert!(
                rungs.contains(&new.ceiling),
                "{}: {}",
                new.ceiling,
                new.seen
            );
            let legacy = resolve(&parse(Some("sctp_pace")), &Entries::default());
            let old = run(lossy(legacy)).await;
            assert!(old.lost > 0, "{}", old.seen);
            assert_eq!(old.limit, Some(false), "{}", old.seen);
            assert_eq!(old.ceiling, CEILING, "{}", old.seen);

            // The same loss on a relay's path, as the pump says it; and on a
            // session with no pump of its own, which only follows another's.
            assert!(new.starts > 0, "{}", new.seen);
            for relayed in [Some(true), None] {
                let cell = Cell {
                    relayed,
                    ..lossy(MediaPaths::default())
                };
                let none = run(cell).await;
                assert_eq!(none.limit, Some(true), "{}", none.seen);
                assert!(none.lost > 0, "{}", none.seen);
                assert_eq!(none.starts, 0, "{relayed:?}: {}", none.seen);
                assert_eq!(none.ceiling, CEILING, "{relayed:?}: {}", none.seen);
            }
        }

        /// The rig delivers: the same session over a path that passes every
        /// size carries the key frame well within the bound.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_rig_carries_the_first_key_frame_on_an_open_path() {
            let run = run(Cell::key_frame(None, MediaPaths::default())).await;
            assert!(
                run.held.is_some_and(|d| d < Duration::from_secs(3)),
                "the open path's key frame took {:?}: {}",
                run.held,
                run.seen
            );
        }
    }
}
