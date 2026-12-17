// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-101 P1 — the remote-desktop session's transport hardening.
//!
//! Two settings on every session's `SettingEngine`, each with its own way
//! back:
//!
//! | Setting | Default | Why | Undo |
//! |---|---|---|---|
//! | SRTP + SRTCP replay window | 64 | Pinned, not switched on. webrtc-srtp's `Session::new` already gives the remote context a 64-packet window when its config has none, so the agent's sessions refused replays before FR-101 too. Setting it here keeps it 64 should a release change that default | `ROOMLERD_SRTP_REPLAY_WINDOW=N` sizes it; `0` sets none, leaving the library's 64 |
//! | DTLS cipher suites | the two ECDHE-AES-128-GCM-SHA256 suites | webrtc-dtls' default list still offers ECDHE-AES-256-CBC-SHA. Every browser we support negotiates GCM | `ROOMLERD_DTLS_LEGACY_SUITES=1` |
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
//! Only the remote-desktop peer reads this. Tunnel and overlay peers build
//! their own engines and are unchanged.

use tunnel_core::env::node_env;
use webrtc::api::setting_engine::SettingEngine;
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

/// What one session's transport is hardened with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// SRTP and SRTCP replay window. 0 sets none, which leaves webrtc-srtp's
    /// session default, also 64: no value switches replay protection off.
    pub replay_window: usize,
    /// Restrict DTLS to [`GCM_SUITES`]; false = webrtc-dtls' default list.
    pub gcm_only: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            replay_window: DEFAULT_REPLAY_WINDOW,
            gcm_only: true,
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

    /// Apply it to a session's engine.
    pub fn apply(&self, setting: &mut SettingEngine) {
        if self.replay_window > 0 {
            setting.set_srtp_replay_protection_window(self.replay_window);
            setting.set_srtcp_replay_protection_window(self.replay_window);
        }
        if self.gcm_only {
            setting.set_dtls_cipher_suites(GCM_SUITES.to_vec());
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
    /// agent's engine carries this module's policy, as `AgentPeer::new`'s
    /// does. The router drops every UDP datagram from the agent whose payload
    /// would not fit 1,280 B of IPv6 through TURN, and passes the rest.
    mod relayed_path_mtu {
        use std::net::IpAddr;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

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
        use crate::test_net::vnet_setting_engine;

        const AGENT_IP: &str = "1.2.3.4";
        const VIEWER_IP: &str = "1.2.3.5";

        /// The largest UDP payload a 1,280 B IPv6 path carries through TURN:
        /// 1,280 less the IPv6 header (40), UDP (8) and TURN's ChannelData
        /// header (4). libwebrtc sizes its own SCTP packets to fit it
        /// (`kSctpMtu`, 1,191 B since M89, webrtc:12495: 1,228 less the DTLS
        /// record header, 13, and the AES-GCM nonce and tag, 24).
        const PATH_BUDGET: usize = 1_280 - 40 - 8 - 4;
        /// About what attempt 4's pump handed its channel in its first
        /// second (79,835 B in 17 frames).
        const KEY_FRAME: usize = 80_000;
        /// The pump's message: 16 KiB at most.
        const MESSAGE: usize = 16 * 1024;
        /// The viewer re-creates a session whose transport delivers nothing
        /// for about this long (`rcDecodeRestart.ts`).
        const VIEWER_BOUND: Duration = Duration::from_secs(10);

        /// What the path did with the agent's datagrams.
        #[derive(Default)]
        struct Path {
            /// `None`: every size passes.
            budget: Option<usize>,
            dropped: AtomicU64,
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
                        false
                    } else {
                        tap.passed.fetch_add(1, Ordering::SeqCst);
                        tap.largest_passed.fetch_max(len, Ordering::SeqCst);
                        true
                    }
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

        /// The viewer offers with a data channel, as the browser does, and
        /// the agent answers. Returns the agent's end once it is open, and
        /// the count of bytes the viewer's end has received.
        async fn connect(
            viewer: &Arc<RTCPeerConnection>,
            agent: &Arc<RTCPeerConnection>,
        ) -> (Arc<RTCDataChannel>, Arc<AtomicU64>) {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Arc<RTCDataChannel>>(1);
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
            let viewer_end = viewer
                .create_data_channel("video", None)
                .await
                .expect("data channel");
            let received = Arc::new(AtomicU64::new(0));
            let counted = Arc::clone(&received);
            viewer_end.on_message(Box::new(move |msg: DataChannelMessage| {
                counted.fetch_add(msg.data.len() as u64, Ordering::SeqCst);
                Box::pin(async {})
            }));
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
            let agent_end = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("the channel opens: every handshake packet fits the path")
                .expect("channel");
            (agent_end, received)
        }

        /// One session's first key frame over a path of `budget`: how long
        /// the viewer took to hold all of it (`None`: not within the
        /// viewer's bound), and what the path saw.
        async fn first_key_frame(budget: Option<usize>) -> (Option<Duration>, String) {
            let path = Arc::new(Path {
                budget,
                ..Default::default()
            });
            let (router, agent_net, viewer_net) = wan(&path).await;
            let agent = peer(agent_net, Some(Policy::default())).await;
            let viewer = peer(viewer_net, None).await;
            let (video, received) = connect(&viewer, &agent).await;
            let t0 = Instant::now();
            let mut left = KEY_FRAME;
            while left > 0 {
                let n = left.min(MESSAGE);
                video
                    .send(&Bytes::from(vec![0x4b; n]))
                    .await
                    .expect("the agent writes");
                left -= n;
            }
            let held = loop {
                if received.load(Ordering::SeqCst) >= KEY_FRAME as u64 {
                    break Some(t0.elapsed());
                }
                if t0.elapsed() >= VIEWER_BOUND {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            let seen = format!(
                "the viewer held {} of {KEY_FRAME} B; the path passed {} of the agent's \
                 datagrams (largest {} B) and dropped {} (largest {} B), budget {budget:?}",
                received.load(Ordering::SeqCst),
                path.passed.load(Ordering::SeqCst),
                path.largest_passed.load(Ordering::SeqCst),
                path.dropped.load(Ordering::SeqCst),
                path.largest_dropped.load(Ordering::SeqCst),
            );
            // A peer must be closed: dropping it frees nothing.
            let _ = agent.close().await;
            let _ = viewer.close().await;
            let _ = router.lock().await.stop().await;
            (held, seen)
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
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_first_key_frame_crosses_a_1280_byte_relayed_path() {
            let (held, seen) = first_key_frame(Some(PATH_BUDGET)).await;
            assert!(
                held.is_some(),
                "the first key frame did not cross a 1,280 B relayed path within {VIEWER_BOUND:?}: \
                 {seen}"
            );
        }

        /// The rig delivers: the same session over a path that passes every
        /// size carries the key frame well within the bound.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_rig_carries_the_first_key_frame_on_an_open_path() {
            let (held, seen) = first_key_frame(None).await;
            assert!(
                held.is_some_and(|d| d < Duration::from_secs(3)),
                "the open path's key frame took {held:?}: {seen}"
            );
        }
    }
}
