// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5099 — a relay the agent learnt as peer-reflexive, as the pumps' two reads
//! of the constrained flag see it: the opening's
//! (`detect_constrained_transport`) and the 5 s re-check's
//! (`current_pair_is_relay`).
//!
//! The viewer's first check can reach the agent through its relay before the
//! relay's candidate does. The ICE agent then learns the relay's address as a
//! `prflx` remote and keeps it selected when the candidate arrives beside it.
//! Both reads took a relay by its candidate's type alone, so such a session ran
//! its whole life with a direct path's rate control.
//!
//! The cells run real peers through the vendored webrtc-ice, on a vnet, whose
//! addresses can be public ones: the device's own fast TURN is told by its
//! loopback or overlay address, so a relay on loopback, where this crate's
//! tests bind (#4500), is never the far one. The fast relay's own cell runs on
//! loopback for that reason.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bson::oid::ObjectId;
use webrtc::api::APIBuilder;
use webrtc::ice::candidate::CandidateType;
use webrtc::ice::network_type::NetworkType;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::turn;
use webrtc::util::vnet::net::{Net, NetConfig};
use webrtc::util::vnet::router::{Router, RouterConfig};

use super::{current_pair_is_relay, detect_constrained_transport};

/// The far TURN server and the hands of a session, on one public network.
const TURN_IP: &str = "198.51.100.5";
const AGENT_IP: &str = "198.51.100.10";
const VIEWER_IP: &str = "198.51.100.20";

/// Where a cell's peers and its TURN server live.
struct World {
    turn: Arc<Net>,
    turn_ip: &'static str,
    /// The agent's vnet and the viewer's; `None` on loopback.
    peers: Option<(Arc<Net>, Arc<Net>)>,
    /// Held while the cell runs: the vnet's router.
    _wan: Option<Arc<tokio::sync::Mutex<Router>>>,
}

impl World {
    /// A vnet with one public network.
    async fn public() -> Self {
        let wan = Arc::new(tokio::sync::Mutex::new(
            Router::new(RouterConfig {
                cidr: "198.51.100.0/24".to_owned(),
                ..Default::default()
            })
            .expect("router"),
        ));
        let mut nets = Vec::new();
        for ip in [TURN_IP, AGENT_IP, VIEWER_IP] {
            let net = Arc::new(Net::new(Some(NetConfig {
                static_ips: vec![ip.to_owned()],
                ..Default::default()
            })));
            let nic = net.get_nic().expect("nic");
            wan.lock()
                .await
                .add_net(Arc::clone(&nic))
                .await
                .expect("add");
            nic.lock()
                .await
                .set_router(Arc::clone(&wan))
                .await
                .expect("route");
            nets.push(net);
        }
        wan.lock().await.start().await.expect("start");
        let viewer = nets.pop().expect("viewer net");
        let agent = nets.pop().expect("agent net");
        World {
            turn: nets.pop().expect("turn net"),
            turn_ip: TURN_IP,
            peers: Some((agent, viewer)),
            _wan: Some(wan),
        }
    }

    /// This machine's loopback, where a relay is the device's own fast TURN.
    fn loopback() -> Self {
        World {
            turn: Arc::new(Net::new(None)),
            turn_ip: "127.0.0.1",
            peers: None,
            _wan: None,
        }
    }

    /// A TURN server over UDP that hands its relays out at `turn_ip`, and its
    /// port.
    async fn turn_server(&self) -> (turn::server::Server, u16) {
        let at: SocketAddr = format!("{}:0", self.turn_ip).parse().expect("address");
        let conn = self.turn.bind(at).await.expect("turn listener");
        let port = conn.local_addr().expect("turn address").port();
        let server = turn::server::Server::new(turn::server::config::ServerConfig {
            realm: "roomler.test".to_owned(),
            auth_handler: Arc::new(Auth),
            conn_configs: vec![turn::server::config::ConnConfig {
                conn,
                relay_addr_generator: Box::new(
                    turn::relay::relay_none::RelayAddressGeneratorNone {
                        address: self.turn_ip.to_owned(),
                        net: Arc::clone(&self.turn),
                    },
                ),
            }],
            channel_bind_timeout: Duration::from_secs(0),
            alloc_close_notify: None,
        })
        .await
        .expect("turn server");
        (server, port)
    }

    /// A peer of this world, with `config`.
    async fn peer(&self, net: Option<&Arc<Net>>, config: RTCConfiguration) -> Arc<Peer> {
        let mut setting = match net {
            Some(net) => {
                let mut setting = crate::test_net::vnet_setting_engine();
                setting.set_vnet(Some(Arc::clone(net)));
                setting
            }
            None => crate::test_net::setting_engine(),
        };
        setting.set_network_types(vec![NetworkType::Udp4]);
        let api = APIBuilder::new().with_setting_engine(setting).build();
        Arc::new(api.new_peer_connection(config).await.expect("peer"))
    }

    /// The agent: host candidates only.
    async fn agent(&self) -> Arc<Peer> {
        let net = self.peers.as_ref().map(|(agent, _)| agent);
        self.peer(net, RTCConfiguration::default()).await
    }

    /// A viewer whose candidates are its relay's alone, from the TURN server at
    /// `port`, or, with `None`, its own host ones alone.
    async fn viewer(&self, port: Option<u16>) -> Arc<Peer> {
        let net = self.peers.as_ref().map(|(_, viewer)| viewer);
        let config = match port {
            Some(port) => RTCConfiguration {
                ice_servers: vec![RTCIceServer {
                    urls: vec![format!("turn:{}:{port}?transport=udp", self.turn_ip)],
                    username: "user".to_owned(),
                    credential: "pass".to_owned(),
                }],
                ice_transport_policy: RTCIceTransportPolicy::Relay,
                ..Default::default()
            },
            None => RTCConfiguration::default(),
        };
        self.peer(net, config).await
    }
}

type Peer = RTCPeerConnection;

/// The credentials the cells' TURN server takes.
struct Auth;

impl turn::auth::AuthHandler for Auth {
    fn auth_handle(
        &self,
        _username: &str,
        _realm: &str,
        _src_addr: SocketAddr,
    ) -> Result<Vec<u8>, turn::Error> {
        Ok(turn::auth::generate_auth_key(
            "user",
            "roomler.test",
            "pass",
        ))
    }
}

/// The viewer offers with a data channel, as the browser does, and the agent
/// answers, with the viewer's candidates held back: the agent learns the
/// viewer's address from its first check, as `prflx`. Returns the candidates
/// held back, once the pair is up.
async fn connect_with_the_viewers_candidates_held(
    viewer: &Arc<Peer>,
    agent: &Arc<Peer>,
) -> Vec<String> {
    let (tx, mut connected) = tokio::sync::mpsc::channel::<()>(1);
    agent.on_peer_connection_state_change(Box::new(move |s| {
        if s == RTCPeerConnectionState::Connected {
            let _ = tx.try_send(());
        }
        Box::pin(async {})
    }));
    viewer
        .create_data_channel("video", None)
        .await
        .expect("channel");
    let offer = viewer.create_offer(None).await.expect("offer");
    let mut gathered = viewer.gathering_complete_promise().await;
    viewer.set_local_description(offer).await.expect("offer in");
    let _ = gathered.recv().await;
    let offer = viewer.local_description().await.expect("offer").sdp;
    let (mut kept, mut held) = (String::new(), Vec::new());
    for line in offer.split_inclusive('\n') {
        match line.trim_end().strip_prefix("a=") {
            Some(c) if c.starts_with("candidate:") => held.push(c.to_owned()),
            Some("end-of-candidates") => {}
            _ => kept.push_str(line),
        }
    }
    agent
        .set_remote_description(RTCSessionDescription::offer(kept).expect("offer"))
        .await
        .expect("the agent takes the offer");
    let answer = agent.create_answer(None).await.expect("answer");
    let mut gathered = agent.gathering_complete_promise().await;
    agent.set_local_description(answer).await.expect("answer");
    let _ = gathered.recv().await;
    let answer = agent.local_description().await.expect("answer");
    viewer
        .set_remote_description(answer)
        .await
        .expect("the viewer takes the answer");
    tokio::time::timeout(Duration::from_secs(15), connected.recv())
        .await
        .expect("the pair is up within 15 s");
    held
}

/// Trickles `candidates` to the agent and waits, 5 s at most, until its ICE
/// agent holds a relay candidate: it adds a trickled one on a task of its own.
async fn trickle_the_relay(agent: &Arc<Peer>, candidates: &[String]) {
    for candidate in candidates {
        agent
            .add_ice_candidate(RTCIceCandidateInit {
                candidate: candidate.clone(),
                ..Default::default()
            })
            .await
            .expect("a candidate the agent takes");
    }
    let dtls = agent.sctp().transport();
    for _ in 0..100 {
        let held = dtls.ice_transport().remote_candidates_stats().await;
        if held
            .iter()
            .flatten()
            .any(|c| c.candidate_type == CandidateType::Relay)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the agent never held the relay candidate");
}

/// The selected remote as the agent names it.
async fn remote_of(agent: &Arc<Peer>) -> (RTCIceCandidateType, String, u16) {
    let dtls = agent.sctp().transport();
    let pair = dtls.ice_transport().get_selected_candidate_pair().await;
    let pair = pair.expect("a selected pair");
    let remote = pair.remote();
    (remote.typ, remote.address.clone(), remote.port)
}

/// What the two reads say of the agent's session: the opening's, and the
/// re-check's from each value the pump can hold.
async fn both_reads(agent: &Arc<Peer>) -> (bool, Option<bool>, Option<bool>) {
    let session = ObjectId::new();
    (
        detect_constrained_transport(agent, session).await,
        re_check(agent, session, false).await,
        re_check(agent, session, true).await,
    )
}

/// A re-check's answer from `previous`. One that finds the ICE agent's list
/// busy says `None`, and the pump keeps its value until the next one: so this
/// asks again, as the pump does, 5 s at most.
async fn re_check(agent: &Arc<Peer>, session: ObjectId, previous: bool) -> Option<bool> {
    for _ in 0..100 {
        let read = current_pair_is_relay(agent, session, previous).await;
        if read.is_some() {
            return read;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// Closes what a cell opened: dropping a peer frees none of its sockets.
async fn close(peers: [&Arc<Peer>; 2], server: Option<turn::server::Server>) {
    for pc in peers {
        let _ = pc.close().await;
    }
    if let Some(server) = server {
        let _ = server.close().await;
    }
}

const DIRECT: (bool, Option<bool>, Option<bool>) = (false, Some(false), Some(false));
const CONSTRAINED: (bool, Option<bool>, Option<bool>) = (true, Some(true), Some(true));

/// #5099 — the viewer's relay, learnt as `prflx` before its candidate came. A
/// session that opens then opens direct, since nothing the agent holds shows a
/// relay. Once the candidate is held, the re-check turns that session
/// constrained, and a session that opens then opens constrained: at the same
/// pair, whose remote is still the `prflx`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_learnt_as_prflx_is_constrained_once_its_candidate_is_held() {
    let world = World::public().await;
    let (server, port) = world.turn_server().await;
    let viewer = world.viewer(Some(port)).await;
    let agent = world.agent().await;
    let held_back = connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let learnt = remote_of(&agent).await;
    let before = both_reads(&agent).await;
    trickle_the_relay(&agent, &held_back).await;
    let after = both_reads(&agent).await;
    let kept = remote_of(&agent).await;
    close([&agent, &viewer], Some(server)).await;
    assert_eq!(
        (learnt.0, learnt.1.as_str()),
        (RTCIceCandidateType::Prflx, TURN_IP),
        "the check taught the agent the relay's address"
    );
    assert_eq!(before, DIRECT, "nothing signalled is at {learnt:?} yet");
    assert_eq!(kept, learnt, "the prflx stays selected");
    assert_eq!(
        after, CONSTRAINED,
        "{kept:?} is a relay the viewer signalled ({held_back:?})"
    );
}

/// #5099 — the opening waits for the ICE agent's list. The agent's own work
/// holds that list for microseconds at a time, and an opening that gave up on a
/// busy one took a relayed session as direct until the first re-check. Here
/// four tasks read the list without a pause, and every opening still finds the
/// relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_opening_finds_the_relay_while_the_agents_list_is_busy() {
    let world = World::public().await;
    let (server, port) = world.turn_server().await;
    let viewer = world.viewer(Some(port)).await;
    let agent = world.agent().await;
    let held_back = connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    trickle_the_relay(&agent, &held_back).await;
    let busy: Vec<_> = (0..4)
        .map(|_| {
            let agent = Arc::clone(&agent);
            tokio::spawn(async move {
                let dtls = agent.sctp().transport();
                loop {
                    let _ = dtls.ice_transport().remote_candidates_stats().await;
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    let mut direct = 0;
    for _ in 0..200 {
        if !detect_constrained_transport(&agent, ObjectId::new()).await {
            direct += 1;
        }
    }
    for task in &busy {
        task.abort();
    }
    close([&agent, &viewer], Some(server)).await;
    assert_eq!(direct, 0, "of 200 openings, taken as direct");
}

/// #5099 — the device's own fast TURN stays unconstrained when it is learnt as
/// `prflx`, as it does when its candidate came first: its relays are on
/// loopback (`crate::encode::relay_addr_is_fast_local`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fast_local_relay_learnt_as_prflx_is_never_constrained() {
    let world = World::loopback();
    let (server, port) = world.turn_server().await;
    let viewer = world.viewer(Some(port)).await;
    let agent = world.agent().await;
    let held_back = connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let before = both_reads(&agent).await;
    trickle_the_relay(&agent, &held_back).await;
    let after = both_reads(&agent).await;
    let kept = remote_of(&agent).await;
    close([&agent, &viewer], Some(server)).await;
    assert_eq!(kept.0, RTCIceCandidateType::Prflx, "{kept:?}");
    assert_eq!((before, after), (DIRECT, DIRECT), "{kept:?}");
}

/// #5099 — a direct peer learnt as `prflx`, as a symmetric NAT teaches one, is
/// never constrained: not while nothing is signalled at its address, and not
/// when a relay is signalled at that very address on another port. That is a
/// viewer behind a NAT whose public address is the TURN server's too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_peer_learnt_as_prflx_is_never_constrained() {
    let world = World::public().await;
    let viewer = world.viewer(None).await;
    let agent = world.agent().await;
    connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let learnt = remote_of(&agent).await;
    let alone = both_reads(&agent).await;
    let beside = format!(
        "candidate:1 1 udp 41885439 {} {} typ relay raddr 0.0.0.0 rport 0",
        learnt.1,
        learnt.2 ^ 1
    );
    trickle_the_relay(&agent, &[beside]).await;
    let with_a_relay = both_reads(&agent).await;
    let kept = remote_of(&agent).await;
    close([&agent, &viewer], None).await;
    assert_eq!(
        (learnt.0, learnt.1.as_str()),
        (RTCIceCandidateType::Prflx, VIEWER_IP)
    );
    assert_eq!(kept, learnt);
    assert_eq!((alone, with_a_relay), (DIRECT, DIRECT), "{kept:?}");
}
