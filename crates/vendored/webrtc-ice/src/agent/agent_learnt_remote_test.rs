//! Roomler patch (#5480): a remote learnt from a packet, when what it is comes
//! over signalling after all.
//!
//! The controlling agent waits before it settles for a pair, by the kind of its
//! candidates: a host none, a server-reflexive one 0.5 s, a peer-reflexive one
//! 1 s, a relay 2 s. The far end's first check can overtake its candidate. The
//! agent then learns the address as peer-reflexive and, upstream, waits that
//! second for an address that is signalled a few milliseconds later as a host.
//!
//! Each cell drives one agent by hand on tokio's paused clock, with real STUN
//! messages, so its times are exact on any machine.

use std::net::IpAddr;

use stun::textattrs::Username;

use super::agent_gather::{overlay_host_priority_override, relay_priority};
use super::agent_vnet_test::MockConn;
use super::*;
use crate::candidate::candidate_base::*;
use crate::candidate::candidate_host::*;
use crate::candidate::candidate_relay::*;
use crate::candidate::candidate_server_reflexive::*;
use crate::control::{AttrControlled, AttrControlling};
use crate::priority::PriorityAttr;
use crate::use_candidate::UseCandidateAttr;

type Cand = Arc<dyn Candidate + Send + Sync>;

/// This agent's own address.
const OWN: SocketAddr = at([192, 168, 0, 2], 5000);
/// The far end's address that a packet comes from.
const LEARNT: SocketAddr = at([198, 51, 100, 7], 7000);
/// Another address of the far end: the direct path beside a relay.
const DIRECT: SocketAddr = at([203, 0, 113, 20], 7001);
/// Its address on the mesh.
const MESH: SocketAddr = at([100, 64, 0, 9], 7002);

const fn at([a, b, c, d]: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), port)
}

const HOST: CandidateType = CandidateType::Host;
const SRFLX: CandidateType = CandidateType::ServerReflexive;
const PRFLX: CandidateType = CandidateType::PeerReflexive;
const RELAY: CandidateType = CandidateType::Relay;

/// A candidate of `kind` at `at`, ranked as an agent ranks its own. The agent's
/// own sends into nothing.
fn candidate(kind: CandidateType, at: SocketAddr, own: bool) -> Cand {
    let ip = at.ip();
    let base_config = CandidateBaseConfig {
        network: "udp".to_owned(),
        address: at.ip().to_string(),
        port: at.port(),
        component: 1,
        conn: own.then(|| Arc::new(MockConn) as Arc<dyn util::Conn + Send + Sync>),
        priority: match kind {
            HOST => overlay_host_priority_override(&ip, 1),
            RELAY => relay_priority(None, &ip, "relay.example", false, 1),
            _ => 0,
        },
        ..Default::default()
    };
    let rel_addr = OWN.ip().to_string();
    Arc::new(
        match kind {
            HOST => CandidateHostConfig {
                base_config,
                ..Default::default()
            }
            .new_candidate_host(),
            SRFLX => CandidateServerReflexiveConfig {
                base_config,
                rel_addr,
                rel_port: 9,
            }
            .new_candidate_server_reflexive(),
            RELAY => CandidateRelayConfig {
                base_config,
                rel_addr,
                rel_port: 9,
                ..Default::default()
            }
            .new_candidate_relay(),
            _ => unreachable!("nobody signals a {kind}"),
        }
        .unwrap(),
    )
}

/// One agent with one candidate of its own, its checks just started, and no
/// task that runs them: a cell does.
struct Side {
    agent: Agent,
    own: Cand,
}

impl Side {
    async fn new(controlling: bool) -> Self {
        Self::with(controlling, HOST).await
    }

    /// With an own candidate of `kind`.
    async fn with(controlling: bool, kind: CandidateType) -> Self {
        let agent = Agent::new(AgentConfig {
            multicast_dns_mode: MulticastDnsMode::Disabled,
            ..Default::default()
        })
        .await
        .unwrap();
        let own = candidate(kind, OWN, true);
        agent
            .internal
            .local_candidates
            .lock()
            .await
            .insert(own.network_type(), vec![Arc::clone(&own)]);
        let (ufrag, pwd) = (
            "far-ufrag".to_owned(),
            "far-end-password-of-a-cell".to_owned(),
        );
        agent
            .internal
            .set_remote_credentials(ufrag, pwd)
            .await
            .unwrap();
        agent
            .internal
            .is_controlling
            .store(controlling, Ordering::SeqCst);
        agent.internal.start().await;
        Self { agent, own }
    }

    /// The far end's candidate arrives over signalling.
    async fn signalled(&self, kind: CandidateType, at: SocketAddr) {
        self.agent
            .internal
            .add_remote_candidate(&candidate(kind, at, false))
            .await;
    }

    /// A check of the far end arrives from `from`, nominating the pair where it
    /// controls the session and `nominates`.
    async fn check_from(&self, from: SocketAddr, nominates: bool) {
        let ai = &self.agent.internal;
        let (username, pwd) = {
            let u = ai.ufrag_pwd.lock().await;
            (
                format!("{}:{}", u.local_ufrag, u.remote_ufrag),
                u.local_pwd.clone(),
            )
        };
        let role: Box<dyn Setter> = if ai.is_controlling.load(Ordering::SeqCst) {
            Box::new(AttrControlled(1))
        } else {
            Box::new(AttrControlling(1))
        };
        let mut parts: Vec<Box<dyn Setter>> = vec![
            Box::new(BINDING_REQUEST),
            Box::new(TransactionId::new()),
            Box::new(Username::new(ATTR_USERNAME, username)),
            role,
            Box::new(PriorityAttr(1)),
        ];
        if nominates {
            parts.push(Box::<UseCandidateAttr>::default());
        }
        parts.push(Box::new(MessageIntegrity::new_short_term_integrity(pwd)));
        parts.push(Box::new(FINGERPRINT));
        let mut check = Message::new();
        check.build(&parts).unwrap();
        ai.handle_inbound(&mut check, &self.own, from).await;
    }

    /// The far end answers the last check that went to `from`.
    async fn answer_from(&self, from: SocketAddr) {
        let ai = &self.agent.internal;
        let id = {
            let pending = ai.pending_binding_requests.lock().await;
            let to_it = pending.iter().rev().find(|r| r.destination == from);
            to_it.expect("a check went there").transaction_id
        };
        let pwd = ai.ufrag_pwd.lock().await.remote_pwd.clone();
        let mut answer = Message::new();
        answer
            .build(&[
                Box::new(BINDING_SUCCESS),
                Box::new(id),
                Box::new(XorMappedAddress {
                    ip: self.own.addr().ip(),
                    port: self.own.port(),
                }),
                Box::new(MessageIntegrity::new_short_term_integrity(pwd)),
                Box::new(FINGERPRINT),
            ])
            .unwrap();
        ai.handle_inbound(&mut answer, &self.own, from).await;
    }

    /// The agent checks its pairs, and `from` answers: the pair to it is valid.
    async fn validated(&self, from: SocketAddr) {
        self.agent.internal.contact_candidates().await;
        self.answer_from(from).await;
    }

    /// What one tick of the agent's checks at `ms` after their start nominates:
    /// the address, and what the agent holds it as.
    async fn nominated_at(&self, ms: u64) -> Option<(SocketAddr, CandidateType)> {
        let at = *self.agent.internal.start_time.lock() + Duration::from_millis(ms);
        let now = Instant::now();
        assert!(now <= at, "the cell is past {ms} ms");
        tokio::time::advance(at - now).await;
        self.agent.internal.contact_candidates().await;
        self.nominated().await
    }

    async fn nominated(&self) -> Option<(SocketAddr, CandidateType)> {
        let pair = self.agent.internal.nominated_pair.lock().await.clone()?;
        Some((pair.remote.addr(), pair.remote.candidate_type()))
    }

    /// Every pair of the checklist: its remote's kind, its priority, its state.
    async fn pairs(&self) -> Vec<(CandidateType, u64, CandidatePairState)> {
        let checklist = self.agent.internal.agent_conn.checklist.lock().await;
        checklist
            .iter()
            .map(|p| {
                let state = p.state.load(Ordering::SeqCst).into();
                (p.remote.candidate_type(), p.priority(), state)
            })
            .collect()
    }
}

fn learnt() -> Option<(SocketAddr, CandidateType)> {
    Some((LEARNT, PRFLX))
}

/// The field's case. The packet comes first, the pair is valid at once, and the
/// address is signalled 60 ms after the start as the host address it is. The
/// next check settles for it; upstream it waited until 1 s.
#[tokio::test(start_paused = true)]
async fn an_address_signalled_after_its_packet_is_taken_without_the_second() {
    let a = Side::new(true).await;
    a.check_from(LEARNT, false).await;
    a.validated(LEARNT).await;
    assert_eq!(
        a.nominated_at(50).await,
        None,
        "nobody has said yet what is there"
    );
    tokio::time::advance(Duration::from_millis(10)).await;
    a.signalled(HOST, LEARNT).await;
    assert_eq!(
        a.nominated_at(61).await,
        learnt(),
        "a host address needs no wait"
    );
    // The far end answers the nomination, and the same pair carries the session.
    a.answer_from(LEARNT).await;
    let selected = a
        .agent
        .internal
        .agent_conn
        .get_selected_pair()
        .expect("a pair");
    assert_eq!(selected.remote.addr(), LEARNT);
    a.agent.close().await.unwrap();
}

/// The same between two ticks of the agent's checks: the far end's next check
/// settles it, as it does where the signalling came first.
#[tokio::test(start_paused = true)]
async fn the_far_ends_next_check_settles_a_learnt_address_once_it_is_signalled() {
    let a = Side::new(true).await;
    a.check_from(LEARNT, false).await;
    a.validated(LEARNT).await;
    tokio::time::advance(Duration::from_millis(50)).await;
    a.check_from(LEARNT, false).await;
    assert_eq!(
        a.nominated().await,
        None,
        "nobody has said yet what is there"
    );
    a.signalled(HOST, LEARNT).await;
    a.check_from(LEARNT, false).await;
    assert_eq!(a.nominated().await, learnt());
    a.agent.close().await.unwrap();
}

/// When an address is taken depends on what it is, not on what came first, the
/// packet or the signalling: a host at once, a server-reflexive address after
/// 0.5 s, a relay after 2 s.
#[tokio::test(start_paused = true)]
async fn the_wait_is_the_signalled_kinds_whichever_came_first() {
    let mut taken = Vec::new();
    for kind in [HOST, SRFLX, RELAY] {
        for packet_first in [false, true] {
            let a = Side::new(true).await;
            if packet_first {
                a.check_from(LEARNT, false).await;
                a.signalled(kind, LEARNT).await;
            } else {
                a.signalled(kind, LEARNT).await;
                a.check_from(LEARNT, false).await;
            }
            a.validated(LEARNT).await;
            let mut at = None;
            for ms in (10..=2500).step_by(10) {
                if a.nominated_at(ms).await.is_some() {
                    at = Some(ms);
                    break;
                }
            }
            taken.push((kind, packet_first, at));
            a.agent.close().await.unwrap();
        }
    }
    let expected = [(HOST, 10), (SRFLX, 510), (RELAY, 2010)]
        .iter()
        .flat_map(|(kind, ms)| [false, true].map(|first| (*kind, first, Some(*ms))))
        .collect::<Vec<_>>();
    assert_eq!(
        taken, expected,
        "(kind, the packet came first, taken at ms)"
    );
}

/// The trap: the packet came through the far end's relay, and nobody has said
/// so. The direct path still wins when it comes within the wait. With no direct
/// path the relay is taken, at 1 s as before.
#[tokio::test(start_paused = true)]
async fn a_learnt_relay_nobody_signalled_leaves_the_direct_path_its_wait() {
    for direct_comes in [true, false] {
        let a = Side::new(true).await;
        a.check_from(LEARNT, false).await;
        a.validated(LEARNT).await;
        assert_eq!(
            a.nominated_at(900).await,
            None,
            "the wait is for the direct path"
        );
        if direct_comes {
            a.signalled(HOST, DIRECT).await;
            a.validated(DIRECT).await;
            let direct = Some((DIRECT, HOST));
            assert_eq!(a.nominated_at(910).await, direct);
        } else {
            assert_eq!(a.nominated_at(1000).await, None);
            assert_eq!(a.nominated_at(1010).await, learnt());
        }
        a.agent.close().await.unwrap();
    }
}

/// The same relay, signalled as one after its packet: it waits as a relay and
/// ranks as a relay. A direct path through a NAT (server-reflexive) that comes
/// 1.5 s after the start still wins; upstream the relay was taken at 1 s, and
/// it outranked that path. With no direct path the relay is taken at 2 s.
#[tokio::test(start_paused = true)]
async fn a_learnt_relay_signalled_as_one_waits_and_ranks_as_a_relay() {
    for direct_comes in [true, false] {
        let a = Side::new(true).await;
        a.check_from(LEARNT, false).await;
        a.validated(LEARNT).await;
        a.signalled(RELAY, LEARNT).await;
        assert_eq!(a.nominated_at(1500).await, None, "a relay waits 2 s");
        if direct_comes {
            a.signalled(SRFLX, DIRECT).await;
            a.validated(DIRECT).await;
            let direct = Some((DIRECT, SRFLX));
            assert_eq!(a.nominated_at(1510).await, direct);
        } else {
            assert_eq!(a.nominated_at(2000).await, None);
            assert_eq!(a.nominated_at(2010).await, learnt());
        }
        a.agent.close().await.unwrap();
    }
}

/// #5578 — a tunnel's exit signals its public address and a relay beside its
/// own addresses. What a client behind a NAT reached it by before, the mesh, is
/// still taken and at the same time: whichever answers first, the relay never
/// goes ahead of the mesh, and the public path does where it is valid by the
/// 0.5 s that the client's own server-reflexive address waits anyway.
#[tokio::test(start_paused = true)]
async fn a_far_ends_relay_never_goes_ahead_of_the_mesh_and_its_public_address_does() {
    let (relay, mesh, public) = ((RELAY, LEARNT), (HOST, MESH), (SRFLX, DIRECT));
    let mut taken = Vec::new();
    for (own, answers) in [
        (SRFLX, vec![mesh]),
        (SRFLX, vec![relay, mesh]),
        (SRFLX, vec![mesh, relay]),
        (SRFLX, vec![relay, mesh, public]),
        (SRFLX, vec![public, mesh, relay]),
        (HOST, vec![relay, mesh]),
        (HOST, vec![mesh, relay]),
    ] {
        let a = Side::with(true, own).await;
        for (kind, at) in [relay, mesh, public] {
            a.signalled(kind, at).await;
        }
        for (_, at) in &answers {
            a.validated(*at).await;
        }
        let mut when = None;
        for ms in (10..=2500).step_by(10) {
            if let Some((at, _)) = a.nominated_at(ms).await {
                when = Some((at, ms));
                break;
            }
        }
        taken.push((own, answers.len(), when));
        a.agent.close().await.unwrap();
    }
    assert_eq!(
        taken,
        [
            (SRFLX, 1, Some((MESH, 510))),
            (SRFLX, 2, Some((MESH, 510))),
            (SRFLX, 2, Some((MESH, 510))),
            (SRFLX, 3, Some((DIRECT, 510))),
            (SRFLX, 3, Some((DIRECT, 510))),
            (HOST, 2, Some((MESH, 10))),
            (HOST, 2, Some((MESH, 10))),
        ],
        "(this end's own address, how many paths are valid, what it takes and at which ms)"
    );
}

/// Remote desktop is the controlled side, and there the browser chooses. What
/// it nominated on a learnt address stays selected when that address is
/// signalled after it, as a host or as a relay. Both candidates and both pairs
/// stay as upstream has them, each with the rank of its own kind: the follow
/// gate and the session's carrier read them.
#[tokio::test(start_paused = true)]
async fn the_controlled_side_keeps_what_the_far_end_chose_and_every_rank() {
    // 2^32 x the lower + 2 x the higher + 1 where the far end's is the higher,
    // of this end's host priority and the far end's.
    const HOSTS: u64 = (126 << 24) + (65535 << 8) + 255;
    let rank = |type_preference: u64| {
        let far = (type_preference << 24) + (65535 << 8) + 255;
        ((1 << 32) - 1) * HOSTS.min(far) + 2 * HOSTS.max(far) + u64::from(far > HOSTS)
    };
    let valid = CandidatePairState::Succeeded;
    for (kind, type_preference) in [(HOST, 126), (RELAY, 0)] {
        let a = Side::new(false).await;
        a.check_from(LEARNT, true).await;
        a.validated(LEARNT).await;
        a.check_from(LEARNT, true).await;
        let selected = || {
            let pair = a.agent.internal.agent_conn.get_selected_pair();
            pair.map(|p| (p.remote.addr(), p.remote.candidate_type()))
        };
        assert_eq!(selected(), learnt(), "the far end chose it");
        a.signalled(kind, LEARNT).await;
        a.nominated_at(1500).await;
        a.check_from(LEARNT, true).await;
        assert_eq!(selected(), learnt(), "and it stays, signalled as {kind}");
        assert_eq!(a.nominated().await, None, "this side nominates nothing");
        let pairs = a.pairs().await;
        let ranks: Vec<_> = pairs.iter().map(|(kind, rank, _)| (*kind, *rank)).collect();
        assert_eq!(ranks, [(PRFLX, rank(110)), (kind, rank(type_preference))]);
        assert_eq!(pairs[0].2, valid);
        a.agent.close().await.unwrap();
    }
}
