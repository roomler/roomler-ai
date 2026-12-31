// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! One reading of a network, for everything that one join or one change tells
//! its devices.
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

use std::collections::{HashMap, HashSet};

use bson::{DateTime, oid::ObjectId};
use roomler_ai_remote_control::{
    models::{NodeRef, OverlayAclMode, OverlayNode},
    signaling::NetmapPeer,
};
use roomler_ai_services::dao::base::DaoError;
use tracing::{error, warn};
use tunnel_core::policy::OverlaySource;

use crate::{
    NetworkState,
    overlay::{AclCtx, NODE_STALE_AFTER_MS, counted, is_up, shape_peer},
    relay_marks::LiveNodes,
};

pub struct NetworkView {
    nodes: Vec<OverlayNode>,
    acl: AclCtx,
    /// Who is there now, by node id.
    reach: HashMap<ObjectId, bool>,
    /// What a rule matches each node by. Empty while the ACL is off: nothing
    /// is matched then, and nothing was read for it.
    sources: HashMap<ObjectId, OverlaySource>,
    live: LiveNodes,
}

impl NetworkView {
    /// Read the network: its row and its nodes, then what stands behind the
    /// nodes, then, only where the ACL compares them, the owners' roles.
    ///
    /// What a failed read does is what it did when each receiver was read for
    /// itself:
    /// - The posture or the rules: the ACL is off for this reading
    ///   ([`crate::overlay::load_acl`] says why netmaps fail open).
    /// - When a device was last heard: every device counts as there.
    ///
    /// The nodes, and the owners and roles while the ACL compares them, are an
    /// error: with no owner at all, every device that a rule names by its owner
    /// would be taken from everybody at once. The caller then tells nobody, as
    /// it does when it cannot read the nodes. One row among them that does not
    /// say what is asked of it is no error: that one device has no owner then,
    /// so only the rules for every device match it.
    pub async fn read(
        state: &NetworkState,
        tenant_id: ObjectId,
        network_id: ObjectId,
    ) -> Result<Self, DaoError> {
        let reads = &state.network_reads;
        let (network, nodes) = tokio::join!(
            reads.network(network_id),
            reads.nodes(tenant_id, network_id)
        );
        let nodes = nodes?;
        let open = |e: DaoError| {
            error!(%tenant_id, %e, "overlay acl: read failed; failing OPEN (netmap shaping)");
        };
        let mode = network
            .map_err(open)
            .map_or(OverlayAclMode::Off, |n| n.acl_mode);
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
        let (agents, tunnel_clients, policies) = tokio::join!(
            reads.agents(&agents),
            reads.tunnel_client_owners(&tunnel_clients),
            async {
                if gating {
                    reads.policies(tenant_id).await
                } else {
                    Ok(Vec::new())
                }
            }
        );
        let acl = policies
            .map_err(open)
            .map_or_else(|()| AclCtx::off(), |policies| AclCtx { mode, policies });

        let cutoff =
            DateTime::from_millis(DateTime::now().timestamp_millis() - NODE_STALE_AFTER_MS);
        let fresh: Option<HashMap<ObjectId, bool>> = match &agents {
            Ok(rows) => Some(
                rows.iter()
                    .map(|(id, a)| (*id, a.last_seen_at.is_some_and(|at| at > cutoff)))
                    .collect(),
            ),
            Err(e) => {
                warn!(%e, "overlay: agent freshness query failed; failing open");
                None
            }
        };
        let reach = nodes
            .iter()
            .filter_map(|n| Some((n.id?, is_up(n, fresh.as_ref()))))
            .collect();

        let mut sources = HashMap::new();
        if acl.gating() {
            let (agents, tunnel_clients) = (agents?, tunnel_clients?);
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
            nodes,
            acl,
            reach,
            sources,
        })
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
