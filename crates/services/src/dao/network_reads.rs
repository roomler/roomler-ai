// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! What an overlay network looks like now: every read that a message about its
//! devices is made from, in a handful of queries whatever the number of
//! devices.
//!
//! All of them go to the primary, whatever the connection string prefers. What
//! is read here is told to devices as the state of their network, right after
//! the write that made it necessary, and a secondary may not have that write
//! yet. The handles are private and all of one kind, so a reader that has only
//! this cannot read anywhere else.

use std::collections::HashMap;

use bson::{DateTime, doc, oid::ObjectId};
use mongodb::Database;
use roomler_ai_db::models::{Role, TenantMember};
use roomler_ai_remote_control::models::{
    Agent, OverlayNetwork, OverlayNode, OverlayPolicy, TunnelClient,
};
use serde::Deserialize;

use super::base::{BaseDao, DaoResult};
use super::tenant::keep_listed;

/// What a network's messages take from the row of a node's agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentFacts {
    pub owner_user_id: ObjectId,
    pub last_seen_at: DateTime,
}

pub struct NetworkReads {
    networks: BaseDao<OverlayNetwork>,
    nodes: BaseDao<OverlayNode>,
    policies: BaseDao<OverlayPolicy>,
    agents: BaseDao<Agent>,
    tunnel_clients: BaseDao<TunnelClient>,
    members: BaseDao<TenantMember>,
    roles: BaseDao<Role>,
}

impl NetworkReads {
    pub fn new(db: &Database) -> Self {
        Self {
            networks: BaseDao::on_the_primary(db, OverlayNetwork::COLLECTION),
            nodes: BaseDao::on_the_primary(db, OverlayNode::COLLECTION),
            policies: BaseDao::on_the_primary(db, OverlayPolicy::COLLECTION),
            agents: BaseDao::on_the_primary(db, Agent::COLLECTION),
            tunnel_clients: BaseDao::on_the_primary(db, TunnelClient::COLLECTION),
            members: BaseDao::on_the_primary(db, TenantMember::COLLECTION),
            roles: BaseDao::on_the_primary(db, Role::COLLECTION),
        }
    }

    pub async fn network(&self, network_id: ObjectId) -> DaoResult<OverlayNetwork> {
        self.networks.find_by_id(network_id).await
    }

    /// The network's live nodes, oldest first.
    pub async fn nodes(
        &self,
        tenant_id: ObjectId,
        network_id: ObjectId,
    ) -> DaoResult<Vec<OverlayNode>> {
        self.nodes
            .find_many(
                doc! { "tenant_id": tenant_id, "network_id": network_id, "deleted_at": null },
                Some(doc! { "created_at": 1 }),
            )
            .await
    }

    /// The tenant's live policies, newest first.
    pub async fn policies(&self, tenant_id: ObjectId) -> DaoResult<Vec<OverlayPolicy>> {
        self.policies
            .find_many(
                doc! { "tenant_id": tenant_id, "deleted_at": null },
                Some(doc! { "created_at": -1 }),
            )
            .await
    }

    /// Who owns each of these agents and when it was last heard, by its id. An
    /// id with no row is not in the answer. No query for an empty list.
    pub async fn agents(&self, ids: &[ObjectId]) -> DaoResult<HashMap<ObjectId, AgentFacts>> {
        #[derive(Deserialize)]
        struct Row {
            #[serde(rename = "_id")]
            id: ObjectId,
            owner_user_id: ObjectId,
            last_seen_at: DateTime,
        }
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        use futures::TryStreamExt;
        let rows: Vec<Row> = self
            .agents
            .collection()
            .clone_with_type::<Row>()
            .find(doc! { "_id": { "$in": ids } })
            .projection(doc! { "owner_user_id": 1, "last_seen_at": 1 })
            .await?
            .try_collect()
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let facts = AgentFacts {
                    owner_user_id: r.owner_user_id,
                    last_seen_at: r.last_seen_at,
                };
                (r.id, facts)
            })
            .collect())
    }

    /// Who owns each of these tunnel clients, by its id, as [`Self::agents`].
    pub async fn tunnel_client_owners(
        &self,
        ids: &[ObjectId],
    ) -> DaoResult<HashMap<ObjectId, ObjectId>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self.tunnel_clients.find_by_ids(ids).await?;
        Ok(rows
            .into_iter()
            .filter_map(|c| Some((c.id?, c.owner_user_id)))
            .collect())
    }

    /// The roles that each of `users` holds in the tenant, for those that are
    /// its members: who is not one is not in the answer (FR-163). Of the ids in
    /// a member's row only roles that the tenant has count, as for
    /// [`super::tenant::TenantDao::member_live_role_ids_in`].
    pub async fn roles_held(
        &self,
        tenant_id: ObjectId,
        users: &[ObjectId],
    ) -> DaoResult<HashMap<ObjectId, Vec<ObjectId>>> {
        if users.is_empty() {
            return Ok(HashMap::new());
        }
        let (roles, members) = futures::future::try_join(
            self.roles.find_many(doc! { "tenant_id": tenant_id }, None),
            self.members.find_many(
                doc! { "tenant_id": tenant_id, "user_id": { "$in": users } },
                None,
            ),
        )
        .await?;
        let live = roles.into_iter().filter_map(|r| r.id).collect();
        Ok(members
            .into_iter()
            .map(|m| (m.user_id, keep_listed(m.role_ids, &live)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dao::base::read_probe;

    /// Each read of a network goes to the primary, whatever the connection
    /// string prefers. No server answers here, so an error says that the read
    /// ran, and the probe says where it was sent.
    #[tokio::test]
    async fn every_read_of_a_network_goes_to_the_primary() {
        let (db, count) = read_probe::database("network_reads");
        let reads = NetworkReads::new(&db);
        let (id, ids) = (ObjectId::new(), [ObjectId::new()]);
        let ran = [
            ("network", reads.network(id).await.is_err()),
            ("nodes", reads.nodes(id, id).await.is_err()),
            ("policies", reads.policies(id).await.is_err()),
            ("agents", reads.agents(&ids).await.is_err()),
            (
                "tunnel_client_owners",
                reads.tunnel_client_owners(&ids).await.is_err(),
            ),
            ("roles_held", reads.roles_held(id, &ids).await.is_err()),
        ];
        for (read, ran) in ran {
            assert!(ran, "{read} did not run");
        }
        assert_eq!(
            read_probe::asked(&count),
            0,
            "a read went by the connection string's preference"
        );

        // `roles_held` ends at the first of its two reads that fails, so each
        // handle is asked for itself as well.
        use mongodb::options::{ReadPreference, SelectionCriteria};
        let primary = |s: Option<&SelectionCriteria>| {
            matches!(
                s,
                Some(SelectionCriteria::ReadPreference(ReadPreference::Primary))
            )
        };
        assert!(primary(reads.roles.collection().selection_criteria()));
        assert!(primary(reads.members.collection().selection_criteria()));

        // The control: the shared handle goes by the preference.
        let shared = BaseDao::<OverlayNode>::new(&db, OverlayNode::COLLECTION);
        assert!(shared.find_by_id(id).await.is_err());
        assert!(read_probe::asked(&count) > 0, "the probe saw no read");
    }

    /// Nothing is asked for nobody.
    #[tokio::test]
    async fn an_empty_list_of_ids_costs_no_query() {
        let (db, _) = read_probe::database("network_reads");
        let reads = NetworkReads::new(&db);
        assert!(reads.agents(&[]).await.unwrap().is_empty());
        assert!(reads.tunnel_client_owners(&[]).await.unwrap().is_empty());
        assert!(
            reads
                .roles_held(ObjectId::new(), &[])
                .await
                .unwrap()
                .is_empty()
        );
    }
}
