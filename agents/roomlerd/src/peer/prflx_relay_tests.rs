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
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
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
use crate::encode::viewer_rate::ViewerFeedback;
use crate::media_deadline::ViewerRelay;

/// The far TURN server and the hands of a session, on one public network.
const TURN_IP: &str = "198.51.100.5";
const AGENT_IP: &str = "198.51.100.10";
const VIEWER_IP: &str = "198.51.100.20";
/// Where a relay behind a 1:1 NAT hands its relays out (#5290). Nothing on the
/// vnet is at it: the agent reaches that relay at `TURN_IP` alone.
const TURN_PUBLIC_IP: &str = "203.0.113.7";

/// The kill switch is one variable of this process (`ROOMLERD_RC_RELAY_BEHIND_NAT`).
/// The cell that turns it off holds this alone; a cell that needs it on shares it.
static SWITCH: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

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
        self.turn_server_handing_out(self.turn_ip).await
    }

    /// [`Self::turn_server`], whose relays are handed out at `public`, as
    /// behind a 1:1 NAT (`external-ip=public/private`): a peer beside the relay
    /// sees its packets come from `turn_ip`, at the port that was handed out.
    async fn turn_server_handing_out(&self, public: &str) -> (turn::server::Server, u16) {
        let at: SocketAddr = format!("{}:0", self.turn_ip).parse().expect("address");
        let conn = self.turn.bind(at).await.expect("turn listener");
        let port = conn.local_addr().expect("turn address").port();
        let server = turn::server::Server::new(turn::server::config::ServerConfig {
            realm: "roomler.test".to_owned(),
            auth_handler: Arc::new(Auth),
            conn_configs: vec![turn::server::config::ConnConfig {
                conn,
                relay_addr_generator: Box::new(
                    turn::relay::relay_static::RelayAddressGeneratorStatic {
                        relay_address: public.parse().expect("address"),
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
    trickle(agent, candidates, CandidateType::Relay).await;
}

/// [`trickle_the_relay`], waiting for a candidate of `kind`.
async fn trickle(agent: &Arc<Peer>, candidates: &[String], kind: CandidateType) {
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
        if held.iter().flatten().any(|c| c.candidate_type == kind) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the agent never held a {kind} candidate");
}

/// The agent's end of the session's `control` channel, wired as `AgentPeer`
/// wires it: what the viewer sends on it goes through the handler, which keeps
/// its reports in `page`. Before the offer, as `AgentPeer` does.
fn take_the_control_channel(agent: &Arc<Peer>, session: ObjectId, page: &Arc<ViewerFeedback>) {
    let page = Arc::clone(page);
    let deadline = crate::media_deadline::Session::register(session, Arc::default());
    agent.on_data_channel(Box::new(move |dc| {
        if dc.label() == "control" {
            let target = Arc::new(std::sync::Mutex::new(super::TargetResolution::Native));
            // Nobody answers a stats ask here.
            let (stats_now, _) = tokio::sync::mpsc::channel(1);
            super::attach_control_handler(
                dc,
                session,
                Arc::default(),
                target,
                deadline.gate(),
                deadline.viewer_relay(),
                Arc::clone(&page),
                Arc::default(),
                stats_now,
                false,
                Arc::default(),
            );
        }
        Box::pin(async {})
    }));
}

/// The page sends `message` on its `control` channel, once that is open.
async fn say(control: &Arc<RTCDataChannel>, message: &str) {
    for _ in 0..100 {
        if control.ready_state() == RTCDataChannelState::Open {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    control.send_text(message.to_owned()).await.expect("sent");
}

/// The selected remote as the agent names it.
async fn remote_of(agent: &Arc<Peer>) -> (RTCIceCandidateType, String, u16) {
    let dtls = agent.sctp().transport();
    let pair = dtls.ice_transport().get_selected_candidate_pair().await;
    let pair = pair.expect("a selected pair");
    let remote = pair.remote();
    (remote.typ, remote.address.clone(), remote.port)
}

/// A relay the viewer signals at the public address, at `port`.
fn relay_at(port: u16) -> String {
    format!("candidate:1 1 udp 41885439 {TURN_PUBLIC_IP} {port} typ relay raddr 0.0.0.0 rport 0")
}

/// What the two reads say of the agent's session: the opening's, and the
/// re-check's from each value the pump can hold, with no report from the viewer.
async fn both_reads(agent: &Arc<Peer>) -> (bool, Option<bool>, Option<bool>) {
    let session = ObjectId::new();
    let viewer = ViewerFeedback::new();
    (
        detect_constrained_transport(agent, session, &viewer).await,
        re_check(agent, session, false, &viewer).await,
        re_check(agent, session, true, &viewer).await,
    )
}

/// The first re-check's answer, from each value the pump can hold, once the
/// viewer's newest `rc:decodestat` since the opening said `report` of its own end.
async fn told(agent: &Arc<Peer>, report: Option<ViewerRelay>) -> (Option<bool>, Option<bool>) {
    let session = ObjectId::new();
    let viewer = ViewerFeedback::new();
    detect_constrained_transport(agent, session, &viewer).await;
    viewer.leg.note(report);
    (
        re_check(agent, session, false, &viewer).await,
        re_check(agent, session, true, &viewer).await,
    )
}

const LIFTED: (Option<bool>, Option<bool>) = (Some(false), Some(false));
const HELD: (Option<bool>, Option<bool>) = (Some(true), Some(true));

/// A re-check's answer from `previous`. One that finds the ICE agent's list
/// busy says `None`, and the pump keeps its value until the next one: so this
/// asks again, as the pump does, 5 s at most.
async fn re_check(
    agent: &Arc<Peer>,
    session: ObjectId,
    previous: bool,
    viewer: &ViewerFeedback,
) -> Option<bool> {
    for _ in 0..100 {
        let read = current_pair_is_relay(agent, session, previous, viewer).await;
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
        if !detect_constrained_transport(&agent, ObjectId::new(), &ViewerFeedback::new()).await {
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

/// #5290 — the lab's pair: a relay behind a 1:1 NAT, with the agent beside it.
/// The viewer signals its relay at the public address, and the agent sees the
/// packets come from the inner one, at the same port. A session that opens
/// there opens constrained, and a re-check keeps it so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_reached_at_another_address_opens_constrained() {
    let _on = SWITCH.read().await;
    let world = World::public().await;
    let (server, port) = world.turn_server_handing_out(TURN_PUBLIC_IP).await;
    let viewer = world.viewer(Some(port)).await;
    let agent = world.agent().await;
    let held_back = connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let before = both_reads(&agent).await;
    trickle_the_relay(&agent, &held_back).await;
    let after = both_reads(&agent).await;
    let seen = remote_of(&agent).await;
    let (named, none) = (
        told(&agent, Some(ViewerRelay::Udp)).await,
        told(&agent, None).await,
    );
    close([&agent, &viewer], Some(server)).await;
    assert_eq!(
        (seen.0, seen.1.as_str()),
        (RTCIceCandidateType::Prflx, TURN_IP),
        "the relay is seen at its inner address"
    );
    let signalled = format!("{TURN_PUBLIC_IP} {} typ relay", seen.2);
    assert!(
        held_back.iter().any(|c| c.contains(&signalled)),
        "signalled at the public address, the same port: {held_back:?}"
    );
    assert_eq!(before, DIRECT, "nothing signalled yet");
    assert_eq!(after, CONSTRAINED, "{seen:?} is the relay of {held_back:?}");
    assert_eq!(
        (named, none),
        (HELD, LIFTED),
        "the viewer's word confirms the match, or lifts it"
    );
}

/// #5290 — a direct viewer whose port is one of its own relays' by chance. It
/// opens constrained, and its report, which names no relay, lifts that at the
/// next re-check. Where the agent holds a candidate the viewer signalled at
/// that address, as behind a symmetric NAT, it never was constrained.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_peer_at_a_relays_port_by_chance_is_let_go() {
    let _on = SWITCH.read().await;
    let world = World::public().await;
    let viewer = world.viewer(None).await;
    let agent = world.agent().await;
    connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let learnt = remote_of(&agent).await;
    trickle_the_relay(&agent, &[relay_at(learnt.2)]).await;
    let by_chance = both_reads(&agent).await;
    let none = told(&agent, None).await;
    let reflexive = format!(
        "candidate:2 1 udp 1694498815 {} {} typ srflx raddr 0.0.0.0 rport 0",
        learnt.1,
        learnt.2 ^ 1
    );
    trickle(&agent, &[reflexive], CandidateType::ServerReflexive).await;
    let behind_a_nat = both_reads(&agent).await;
    let kept = remote_of(&agent).await;
    close([&agent, &viewer], None).await;
    assert_eq!(learnt.0, RTCIceCandidateType::Prflx);
    assert_eq!(kept, learnt);
    assert_eq!(by_chance, CONSTRAINED, "{learnt:?}, by its port alone");
    assert_eq!(none, LIFTED, "its report names no relay");
    assert_eq!(behind_a_nat, DIRECT, "its own address, another port");
}

/// #5290 — an honest browser and a direct session. The two directions can ride
/// different pairs: the agent sends the video to the viewer's own address, which
/// it learnt as `prflx`, while the browser has selected its far TURN for what it
/// sends, and reports that relay every second. The video crosses no relay, so
/// the session keeps the direct rate for as long as that lasts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_sends_through_its_relay_does_not_slow_a_direct_session() {
    let _on = SWITCH.read().await;
    let world = World::public().await;
    let viewer = world.viewer(None).await;
    let agent = world.agent().await;
    connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let learnt = remote_of(&agent).await;
    trickle_the_relay(&agent, &[relay_at(learnt.2 ^ 1)]).await;
    let (session, page) = (ObjectId::new(), ViewerFeedback::new());
    let opening = detect_constrained_transport(&agent, session, &page).await;
    let (mut flag, mut re_checks) = (opening, Vec::new());
    for _ in 0..4 {
        page.leg.note(Some(ViewerRelay::Udp));
        flag = re_check(&agent, session, flag, &page).await.unwrap_or(flag);
        re_checks.push(flag);
    }
    close([&agent, &viewer], None).await;
    assert_eq!(
        (learnt.0, learnt.1.as_str()),
        (RTCIceCandidateType::Prflx, VIEWER_IP)
    );
    assert!(!opening, "{learnt:?} is no relay");
    assert_eq!(re_checks, [false; 4], "held by the browser's own pair");
}

/// #5290 — a report is about the pair the pump had when it came. The pump opened
/// on one pair and re-checked it, the page said of it that no relay carries it,
/// and then the agent's selected pair is another, at a relay's port. The report
/// says nothing of that one: the port holds, until a newer report lifts it.
///
/// Two sessions of the vnet stand for the two pairs, under one viewer's reports:
/// a vnet peer here has one address, so its own session has one pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_about_the_pair_before_a_switch_lifts_nothing() {
    let _on = SWITCH.read().await;
    let world = World::public().await;
    let (viewer, agent) = (world.viewer(None).await, world.agent().await);
    connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let (next_viewer, next_agent) = (world.viewer(None).await, world.agent().await);
    connect_with_the_viewers_candidates_held(&next_viewer, &next_agent).await;
    let next = remote_of(&next_agent).await;
    trickle_the_relay(&next_agent, &[relay_at(next.2)]).await;
    let (session, page) = (ObjectId::new(), ViewerFeedback::new());
    let opening = detect_constrained_transport(&agent, session, &page).await;
    let first = re_check(&agent, session, false, &page).await;
    page.leg.note(None);
    let switched = re_check(&next_agent, session, true, &page).await;
    page.leg.note(None);
    let newer = re_check(&next_agent, session, true, &page).await;
    close([&agent, &viewer], None).await;
    close([&next_agent, &next_viewer], None).await;
    assert_eq!((opening, first), (false, Some(false)));
    assert_eq!(switched, Some(true), "the report was about the pair before");
    assert_eq!(newer, Some(false), "this one is about {next:?}");
}

/// #5290 — the whole road of a report, from the page's message on the control
/// channel to the pump's re-check: `rc:decodestat` with `relay` or without it,
/// through the handler `AgentPeer` attaches to that channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_on_the_control_channel_reaches_the_pumps_re_check() {
    let _on = SWITCH.read().await;
    let world = World::public().await;
    let (viewer, agent) = (world.viewer(None).await, world.agent().await);
    let (session, page) = (ObjectId::new(), Arc::new(ViewerFeedback::new()));
    take_the_control_channel(&agent, session, &page);
    let control = viewer.create_data_channel("control", None).await;
    let control = control.expect("channel");
    connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let learnt = remote_of(&agent).await;
    trickle_the_relay(&agent, &[relay_at(learnt.2)]).await;
    let opening = detect_constrained_transport(&agent, session, &page).await;
    let unheard = re_check(&agent, session, true, &page).await;
    let mut heard = Vec::new();
    for (message, want) in [
        (r#"{"t":"rc:decodestat","fps":30}"#, false),
        (r#"{"t":"rc:decodestat","fps":30,"relay":"udp"}"#, true),
    ] {
        say(&control, message).await;
        // The message takes its time over the channel: 5 s at most.
        let mut flag = None;
        for _ in 0..100 {
            flag = re_check(&agent, session, !want, &page).await;
            if flag == Some(want) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        heard.push((flag, Some(want)));
    }
    close([&agent, &viewer], None).await;
    crate::session_telemetry::forget(session);
    assert_eq!((opening, unheard), (true, Some(true)), "by its port alone");
    for (flag, want) in heard {
        assert_eq!(flag, want, "what the page said reaches the pump");
    }
}

/// #5290 — what the far end's word can do, and what it cannot. It holds no
/// session at a relay's rate where the agent sees no relay, and it does not lift
/// a relay the agent sees for itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_viewers_word_holds_no_direct_session_and_lifts_no_relay_the_agent_sees() {
    let _on = SWITCH.read().await;
    let world = World::public().await;
    let viewer = world.viewer(None).await;
    let agent = world.agent().await;
    connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    let direct = (
        told(&agent, None).await,
        told(&agent, Some(ViewerRelay::Tls)).await,
    );
    close([&agent, &viewer], None).await;
    assert_eq!(direct, (LIFTED, LIFTED), "no word raises a direct peer");

    let world = World::public().await;
    let (server, port) = world.turn_server().await;
    let viewer = world.viewer(Some(port)).await;
    let agent = world.agent().await;
    let held_back = connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    trickle_the_relay(&agent, &held_back).await;
    let exact = told(&agent, None).await;
    close([&agent, &viewer], Some(server)).await;
    assert_eq!(exact, HELD, "at the relay's exact address");
}

/// #5290 — the kill switch gives the rule before it back, at both reads: on the
/// lab's pair no port shows the relay, whatever the viewer reports. Every word
/// for "off" that a switch takes turns it off. On again, the same session reads
/// as relayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_switch_off_gives_the_rule_before_it_back() {
    let _alone = SWITCH.write().await;
    let world = World::public().await;
    let (server, port) = world.turn_server_handing_out(TURN_PUBLIC_IP).await;
    let viewer = world.viewer(Some(port)).await;
    let agent = world.agent().await;
    let held_back = connect_with_the_viewers_candidates_held(&viewer, &agent).await;
    trickle_the_relay(&agent, &held_back).await;
    // Puts the variable back however this cell ends.
    let saved = tunnel_core::env::test_env::Saved::cleared("RC_RELAY_BEHIND_NAT");
    let mut off = Vec::new();
    for word in ["0", "off", "false", "no"] {
        // SAFETY: nothing else in this process writes the variable, and std's
        // lock covers a read beside the write. Every cell here that needs the
        // switch on waits for `SWITCH`. One outside this file reads it on a pair
        // that is no match by port, so it reads the same either way.
        unsafe { tunnel_core::env::test_env::set("RC_RELAY_BEHIND_NAT", word) };
        let reads = both_reads(&agent).await;
        off.push((word, reads, told(&agent, Some(ViewerRelay::Udp)).await));
    }
    drop(saved);
    let on = both_reads(&agent).await;
    close([&agent, &viewer], Some(server)).await;
    for (word, reads, told) in off {
        assert_eq!((reads, told), (DIRECT, LIFTED), "{word}");
    }
    assert_eq!(on, CONSTRAINED);
}
