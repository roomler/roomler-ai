// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5578 — the ICE servers the exit of a `webrtc-dc-v1` session gathers with.
//!
//! The server makes them when the session is opened: a STUN server, and a relay
//! with an account charged to the org where a relay is configured. The opener
//! gets them in `rc:tunnel.opened`. Its exit gets the same servers here, in the
//! session's first `rc:tunnel.sdp.offer`, with an account of its own. Without
//! them the exit has the addresses of its own interfaces to offer and nothing
//! else, so two devices behind two routers meet only over the mesh.
//!
//! - **Once a session.** The first offer takes the list, whatever comes of it,
//!   and a repeated offer carries none, so that no offer makes an exit hold more
//!   places at the relay than its session's.
//! - **Only where the org's tunnel policies admit the opener toward the exit**
//!   for at least one destination, by the question a forward is decided with
//!   ([`super::opener_admitted`]).
//! - **A no costs the list, never the offer.** So does a policy that cannot be
//!   read, or not within [`ASKED_WITHIN`]. The offer then goes out as it did
//!   before #5578.

use std::fmt::{self, Display};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::IceServer;
use tracing::debug;

/// How long a session's first offer waits for the policies. A forward's own
/// read of them has the database driver's bound alone; FR-158's claim makes the
/// same reads under this one.
const ASKED_WITHIN: Duration = crate::tunnel_resume::CLAIM_DEADLINE;

/// A session's list until its first offer takes it, one for all the clones of
/// the session: a tunnel client's socket hands a clone to each frame's handler.
#[derive(Clone, Default)]
pub(super) struct ExitIce(Arc<Mutex<Vec<IceServer>>>);

/// Without the list: it holds an account at the relay, and a session is printed
/// whole.
impl fmt::Debug for ExitIce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExitIce")
    }
}

impl ExitIce {
    pub(super) fn new(list: Vec<IceServer>) -> Self {
        Self(Arc::new(Mutex::new(list)))
    }

    /// What the offer of `session` at hand carries to the exit: the list, for
    /// the session's first offer and where `admitted` says yes in time, and
    /// nothing otherwise. `admitted` is asked only while the list is here.
    pub(super) async fn for_offer<E: Display>(
        &self,
        session: ObjectId,
        admitted: impl Future<Output = Result<bool, E>>,
    ) -> Vec<IceServer> {
        let list = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        if list.is_empty() {
            return list;
        }
        let why = match tokio::time::timeout(ASKED_WITHIN, admitted).await {
            Ok(Ok(true)) => return list,
            Ok(Ok(false)) => "no tunnel policy admits the opener toward this exit".to_string(),
            Ok(Err(e)) => format!("the tunnel policies could not be read: {e}"),
            Err(_) => format!("the tunnel policies were not read within {ASKED_WITHIN:?}"),
        };
        debug!(%session, why, "the exit gets no ICE servers with this session's offer");
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::{Principal, SubjectReader, opener_admitted};
    use bson::DateTime;
    use std::convert::Infallible;
    use tunnel_core::policy::{
        DestinationRule, HostPattern, PolicySubject, PolicyTarget, PortRange, ProtocolKind,
        TunnelPolicy,
    };

    fn list() -> Vec<IceServer> {
        vec![
            IceServer {
                urls: vec!["stun:stun.example:3478".into()],
                username: None,
                credential: None,
            },
            IceServer {
                urls: vec!["turn:relay.example:3478".into()],
                username: Some("1700000600:a-session:org-o".into()),
                credential: Some("a-password".into()),
            },
        ]
    }

    fn urls(list: &[IceServer]) -> Vec<&str> {
        list.iter().map(|s| s.urls[0].as_str()).collect()
    }

    const BOTH: [&str; 2] = ["stun:stun.example:3478", "turn:relay.example:3478"];

    /// The first offer takes the list, through any clone of the session. A later
    /// one has none, and asks nothing for it.
    #[tokio::test]
    async fn the_first_offer_carries_the_list_and_no_later_one() {
        let sid = ObjectId::new();
        let held = ExitIce::new(list());
        let first = held
            .clone()
            .for_offer(sid, async { Ok::<_, Infallible>(true) })
            .await;
        assert_eq!(urls(&first), BOTH);
        for again in [held.clone(), held] {
            let none = again
                .for_offer(sid, async {
                    panic!("a repeated offer asks nothing") as Result<bool, Infallible>
                })
                .await;
            assert!(none.is_empty(), "{:?}", urls(&none));
        }
    }

    /// A read that never answers holds the offer for its bound and no longer,
    /// and one that fails does not hold it. Either costs the list, for the
    /// session's later offers too.
    #[tokio::test(start_paused = true)]
    async fn a_read_that_hangs_holds_the_offer_for_its_bound_and_costs_the_list() {
        let sid = ObjectId::new();
        let from = tokio::time::Instant::now();
        let held = ExitIce::new(list());
        let offer = held.for_offer(sid, std::future::pending::<Result<bool, Infallible>>());
        let none = tokio::time::timeout(Duration::from_secs(600), offer)
            .await
            .expect("the offer goes out");
        assert!(none.is_empty(), "{:?}", urls(&none));
        assert_eq!(from.elapsed(), Duration::from_secs(5));

        let failed = ExitIce::new(list());
        let none = failed
            .for_offer(sid, async { Err::<bool, _>("no primary") })
            .await;
        assert!(none.is_empty(), "{:?}", urls(&none));
        assert_eq!(from.elapsed(), Duration::from_secs(5), "at once");
        for later in [held, failed] {
            let none = later
                .for_offer(sid, async { Ok::<_, Infallible>(true) })
                .await;
            assert!(none.is_empty(), "{:?}", urls(&none));
        }
    }

    /// A session printed whole names no account.
    #[test]
    fn a_printed_session_holds_no_account() {
        let printed = format!("{:?}", ExitIce::new(list()));
        assert_eq!(printed, "ExitIce");
    }

    /// The database as one case has it.
    struct Reads {
        roles: Result<Vec<ObjectId>, &'static str>,
        member: Result<bool, &'static str>,
    }

    impl SubjectReader for Reads {
        type Error = &'static str;

        fn roles(
            &mut self,
            _tenant: ObjectId,
            _user: ObjectId,
        ) -> impl Future<Output = Result<Vec<ObjectId>, Self::Error>> + Send {
            std::future::ready(self.roles.clone())
        }

        fn is_member(
            &mut self,
            _tenant: ObjectId,
            _user: ObjectId,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            std::future::ready(self.member)
        }
    }

    /// The list goes to the exit where one live policy names the opener and that
    /// very exit and allows one port, and nowhere else: what every forward of
    /// the session would be refused by leaves the exit without it.
    #[tokio::test]
    async fn the_exit_gets_the_list_only_where_a_policy_admits_the_opener_toward_it() {
        let (org, owner, device, exit) = (
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
        );
        let role = ObjectId::new();
        let policy = |subject, target| TunnelPolicy {
            id: Some(ObjectId::new()),
            tenant_id: org,
            name: "one port".into(),
            subjects: vec![subject],
            targets: vec![target],
            allowlist: vec![DestinationRule {
                host_pattern: HostPattern::Exact("db".into()),
                port_range: PortRange {
                    low: 5432,
                    high: 5432,
                },
                proto: ProtocolKind::Tcp,
            }],
            max_concurrent_flows: None,
            max_bytes_per_session: None,
            created_at: DateTime::now(),
            updated_at: DateTime::now(),
            deleted_at: None,
        };
        let here = || PolicyTarget::AgentId { agent_id: exit };
        let elsewhere = || PolicyTarget::AgentId {
            agent_id: ObjectId::new(),
        };
        let person = || PolicySubject::UserId { user_id: owner };
        let in_role = || PolicySubject::RoleId { role_id: role };
        let deleted = TunnelPolicy {
            deleted_at: Some(DateTime::now()),
            ..policy(PolicySubject::AllUsers, here())
        };
        let allows_nothing = TunnelPolicy {
            allowlist: vec![],
            ..policy(PolicySubject::AllUsers, here())
        };
        let other_device = PolicySubject::AgentId {
            agent_id: ObjectId::new(),
        };
        let as_usual = || Reads {
            roles: Ok(vec![role]),
            member: Ok(true),
        };
        let cases = [
            (
                "one port, everybody, this exit",
                vec![policy(PolicySubject::AllUsers, here())],
                as_usual(),
                true,
            ),
            (
                "one port, everybody, every exit",
                vec![policy(PolicySubject::AllUsers, PolicyTarget::AllAgents)],
                as_usual(),
                true,
            ),
            (
                "the opener's owner",
                vec![policy(person(), here())],
                as_usual(),
                true,
            ),
            (
                "a role of the owner's",
                vec![policy(in_role(), here())],
                as_usual(),
                true,
            ),
            ("no policy", vec![], as_usual(), false),
            (
                "another exit's policy",
                vec![policy(PolicySubject::AllUsers, elsewhere())],
                as_usual(),
                false,
            ),
            ("a deleted policy", vec![deleted], as_usual(), false),
            (
                "a policy that allows no destination",
                vec![allows_nothing],
                as_usual(),
                false,
            ),
            (
                "another device's policy",
                vec![policy(other_device, here())],
                as_usual(),
                false,
            ),
            (
                "the owner, a member no more",
                vec![policy(person(), here())],
                Reads {
                    member: Ok(false),
                    ..as_usual()
                },
                false,
            ),
            (
                "the owner, whose membership cannot be read",
                vec![policy(person(), here())],
                Reads {
                    member: Err("no primary"),
                    ..as_usual()
                },
                false,
            ),
            (
                "a role, and the roles cannot be read",
                vec![policy(in_role(), here())],
                Reads {
                    roles: Err("no primary"),
                    ..as_usual()
                },
                false,
            ),
        ];
        let mut got = Vec::new();
        let mut want = Vec::new();
        for (case, policies, mut reads, admitted) in cases {
            let given = ExitIce::new(list())
                .for_offer(
                    ObjectId::new(),
                    opener_admitted(
                        &mut reads,
                        &policies,
                        org,
                        owner,
                        Principal::Agent(device),
                        exit,
                    ),
                )
                .await;
            got.push((case, urls(&given).len()));
            want.push((case, if admitted { 2 } else { 0 }));
        }
        assert_eq!(got, want, "(the policies, the servers the exit gets)");
    }
}
