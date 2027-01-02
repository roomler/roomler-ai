// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! One reading of a network, for everything that one pass tells its devices
//! ([`crate::teller`]).
//!
//! A message about a device is shaped for the one that gets it, and the
//! shaping needs the receiver's owner, the owner's roles and the presence of
//! the devices the message names. Reading those for one receiver at a time
//! costs two queries a receiver, so N devices that join together cost 2N²: the
//! hour a server is replaced is the hour the database can afford that least.
//! Here they are read for the whole network at once, in the same few queries
//! for 5 devices and for 500
//! ([`roomler_ai_services::dao::network_reads::NetworkReads`]). Between the first
//! message and the last nothing more is read, so all receivers of a change hear
//! the same state.
//!
//! A reading is whole or it is none. What could not be read is not guessed:
//! the caller tells nobody anything and reads again. The one row that is no
//! reason for that is an access rule's: a rule only ever grants, so one that is
//! not in a form this server knows grants nothing, and the rest is as it is
//! ([`roomler_ai_services::dao::overlay_policy::AccessRules`]).

use std::collections::{HashMap, HashSet};

use bson::{DateTime, oid::ObjectId};
use futures::future::try_join;
use roomler_ai_remote_control::{
    models::{AgentStatus, NodeRef, OverlayAclMode, OverlayNetwork, OverlayNode},
    signaling::NetmapPeer,
};
use roomler_ai_services::dao::{base::OddRow, network_reads::Unread, overlay_policy::AccessRules};
use tracing::{debug, warn};
use tunnel_core::policy::OverlaySource;

use crate::{
    NetworkState,
    overlay::{AclCtx, NODE_STALE_AFTER_MS, counted, is_up, shape_peer},
    relay_marks::LiveNodes,
};

/// What a full list carries beside the rows, read only when one is due.
#[derive(Debug, Default)]
pub(crate) struct ForLists {
    /// The network's blocks, in order; none for one from before the registry.
    pub blocks: Vec<String>,
    pub magic_domain: Option<String>,
    pub nameservers: Vec<String>,
}

pub struct NetworkView {
    network: OverlayNetwork,
    nodes: Vec<OverlayNode>,
    for_lists: ForLists,
    acl: AclCtx,
    /// The rules that grant nothing, since they cannot be read. None while the
    /// ACL is off: no rule is read then.
    odd_rules: Vec<OddRow>,
    /// Who is there now, by node id.
    reach: HashMap<ObjectId, bool>,
    /// What a rule matches each node by. Empty while the ACL is off: nothing
    /// is matched then, and nothing was read for it.
    sources: HashMap<ObjectId, OverlaySource>,
    live: LiveNodes,
}

/// #5600 — a device whose last heartbeat on its row is old, and which has its record in
/// Redis, is there: it is connected to a pod, which renews the record as it reads the
/// heartbeat and writes the row once the database takes the write. Right after an outage
/// of the database every row is old. Whoever is told then that a device is away goes by
/// that until the next news of it, and a heartbeat is no news.
///
/// Asked only about nodes that did not leave, so in a quiet network about none. Without
/// an answer the rows decide.
async fn heard_by_another_pod(
    state: &NetworkState,
    nodes: &[OverlayNode],
    fresh: &mut HashMap<ObjectId, bool>,
) {
    let Some(redis) = &state.redis_pubsub else {
        return;
    };
    let silent = nodes.iter().filter_map(|node| match &node.node_ref {
        NodeRef::Agent { agent_id } if matches!(node.status, AgentStatus::Online) => {
            (fresh.get(agent_id) == Some(&false)).then_some(*agent_id)
        }
        _ => None,
    });
    let silent: Vec<ObjectId> = silent.collect();
    if silent.is_empty() {
        return;
    }
    let hexes: Vec<String> = silent.iter().map(|id| id.to_hex()).collect();
    match redis.agent_presence_get_many(&hexes).await {
        Ok(records) => {
            let heard = silent.into_iter().zip(records);
            fresh.extend(heard.map(|(id, record)| (id, record.is_some())));
        }
        Err(e) => debug!(%e, "overlay: the presence records could not be read; the rows decide"),
    }
}

impl NetworkView {
    /// Read the network: its row and its nodes, then what stands behind the
    /// nodes and, for `lists`, what a full list carries beside them, then, only
    /// where the ACL compares them, the owners' roles.
    ///
    /// The queries go out two by two and not all at once: the readings share the
    /// database's connections with everything else
    /// ([`crate::teller`]'s limits count on it).
    ///
    /// Any of them that fails is an error for the whole reading. A posture that
    /// could not be read is not "off", and with no owner at all, every device
    /// that a rule names by its owner would be taken from everybody at once. One
    /// row among them that does not say what is asked of it is no error: that one
    /// device has no owner then, so only the rules for every device match it.
    pub async fn read(
        state: &NetworkState,
        tenant_id: ObjectId,
        network_id: ObjectId,
        lists: bool,
    ) -> Result<Self, Unread> {
        let reads = &state.network_reads;
        let (network, nodes) = try_join(
            reads.network(network_id),
            reads.nodes(tenant_id, network_id),
        )
        .await?;
        let mode = network.acl_mode;
        let gating = !matches!(mode, OverlayAclMode::Off);

        let mut agents = Vec::new();
        let mut tunnel_clients = Vec::new();
        for node in &nodes {
            match &node.node_ref {
                NodeRef::Agent { agent_id } => agents.push(*agent_id),
                NodeRef::TunnelClient { tunnel_client_id } if gating => {
                    tunnel_clients.push(*tunnel_client_id)
                }
                NodeRef::TunnelClient { .. } => {}
            }
        }
        let the_rest = async {
            let owners = reads.tunnel_client_owners(&tunnel_clients).await?;
            let rules = if gating {
                reads.policies(tenant_id).await?
            } else {
                AccessRules::default()
            };
            let mut for_lists = ForLists::default();
            if lists {
                for_lists.blocks = reads.blocks(network_id).await?;
                (for_lists.magic_domain, for_lists.nameservers) =
                    reads.magic_dns(tenant_id).await?;
            }
            Ok::<_, Unread>((owners, rules, for_lists))
        };
        let agents = async { Ok(reads.agents(&agents).await?) };
        let (agents, (tunnel_clients, rules, for_lists)) = try_join(agents, the_rest).await?;
        let acl = AclCtx {
            mode,
            policies: rules.known,
        };

        let cutoff =
            DateTime::from_millis(DateTime::now().timestamp_millis() - NODE_STALE_AFTER_MS);
        let mut fresh: HashMap<ObjectId, bool> = agents
            .iter()
            .map(|(id, a)| (*id, a.last_seen_at.is_some_and(|at| at > cutoff)))
            .collect();
        heard_by_another_pod(state, &nodes, &mut fresh).await;
        let reach = nodes
            .iter()
            .filter_map(|n| Some((n.id?, is_up(n, Some(&fresh)))))
            .collect();

        let mut sources = HashMap::new();
        if acl.gating() {
            let owner = |node: &OverlayNode| match &node.node_ref {
                NodeRef::Agent { agent_id } => agents.get(agent_id).and_then(|a| a.owner_user_id),
                NodeRef::TunnelClient { tunnel_client_id } => {
                    tunnel_clients.get(tunnel_client_id).copied()
                }
            };
            let owners: HashSet<ObjectId> = nodes.iter().filter_map(&owner).collect();
            let owners: Vec<ObjectId> = owners.into_iter().collect();
            let held = reads.roles_held(tenant_id, &owners).await?;
            for node in &nodes {
                let Some(node_id) = node.id else { continue };
                let owner = owner(node);
                if owner.is_none() {
                    warn!(%node_id,
                        "overlay acl: backing row unreadable; owner-scoped rules will not match this node");
                }
                let held = owner.and_then(|owner| held.get(&owner).cloned());
                let (owner_user_id, role_ids) = counted(owner, held);
                sources.insert(
                    node_id,
                    OverlaySource {
                        node_id,
                        owner_user_id,
                        role_ids,
                    },
                );
            }
        }
        Ok(Self {
            live: LiveNodes::of(&nodes),
            network,
            nodes,
            for_lists,
            acl,
            odd_rules: rules.odd,
            reach,
            sources,
        })
    }

    /// A reading made by hand: `owners` by node id, each of them a member
    /// without a role. `heard` is [`is_up`]'s.
    #[cfg(test)]
    pub(crate) fn made(
        network: OverlayNetwork,
        nodes: Vec<OverlayNode>,
        policies: Vec<roomler_ai_remote_control::models::OverlayPolicy>,
        owners: &HashMap<ObjectId, ObjectId>,
        heard: Option<&HashMap<ObjectId, bool>>,
    ) -> Self {
        let ids = || nodes.iter().filter_map(|n| Some((n.id?, n)));
        let source = |node_id: ObjectId| OverlaySource {
            node_id,
            owner_user_id: owners.get(&node_id).copied(),
            role_ids: Vec::new(),
        };
        Self {
            acl: AclCtx {
                mode: network.acl_mode,
                policies,
            },
            odd_rules: Vec::new(),
            reach: ids().map(|(id, n)| (id, is_up(n, heard))).collect(),
            sources: ids().map(|(id, _)| (id, source(id))).collect(),
            live: LiveNodes::of(&nodes),
            for_lists: ForLists::default(),
            network,
            nodes,
        }
    }

    pub(crate) fn network(&self) -> &OverlayNetwork {
        &self.network
    }

    /// Empty when the reading was not for lists.
    pub(crate) fn for_lists(&self) -> &ForLists {
        &self.for_lists
    }

    /// The network's live nodes, oldest first.
    pub fn nodes(&self) -> &[OverlayNode] {
        &self.nodes
    }

    /// The node as this reading has it; `None` when it is not in the network.
    pub fn node(&self, id: ObjectId) -> Option<&OverlayNode> {
        self.nodes.iter().find(|n| n.id == Some(id))
    }

    pub fn acl(&self) -> &AclCtx {
        &self.acl
    }

    /// The access rules that this reading found and could not read.
    pub(crate) fn odd_rules(&self) -> &[OddRow] {
        &self.odd_rules
    }

    #[cfg(test)]
    pub(crate) fn with_odd_rules(mut self, odd_rules: Vec<OddRow>) -> Self {
        self.odd_rules = odd_rules;
        self
    }

    /// Whether the node is there now. A node that is not in the reading counts
    /// as there, as in [`crate::overlay::reachability`]'s map.
    pub fn is_there(&self, node: &OverlayNode) -> bool {
        node.id
            .and_then(|id| self.reach.get(&id))
            .copied()
            .unwrap_or(true)
    }

    /// What a rule matches the node by.
    pub fn source(&self, node: &OverlayNode) -> OverlaySource {
        let node_id = node.id.unwrap_or_default();
        self.sources
            .get(&node_id)
            .cloned()
            .unwrap_or(OverlaySource {
                node_id,
                owner_user_id: None,
                role_ids: Vec::new(),
            })
    }

    /// `about`'s row as `to` gets it, or `None` when it may not see the node.
    /// The rules for the way back ship only while the ACL is enforced: `Warn`
    /// observes and never denies.
    pub fn row(&self, to: &OverlayNode, about: &OverlayNode, there: bool) -> Option<NetmapPeer> {
        let about_source = self.acl.enforcing().then(|| self.source(about));
        shape_peer(
            &self.acl,
            &self.source(to),
            about,
            about_source.as_ref(),
            there,
            &self.live,
        )
    }
}
