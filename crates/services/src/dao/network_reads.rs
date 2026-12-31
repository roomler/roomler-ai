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
//!
//! What stands behind a node is read by the fields that are used, and a field
//! that one row has in a form this server does not know (a newer server wrote
//! it, say) is that one device's affair: it counts as not there, with a
//! warning, and the others are read. A query that fails is an error for all,
//! and so is a network, a node or a policy that is not in such a form: without
//! it, what is read would say something else ([`Unread`]).

use std::collections::HashMap;

use bson::{Bson, DateTime, Document, RawDocumentBuf, doc, oid::ObjectId};
use futures::TryStreamExt;
use mongodb::Database;
use roomler_ai_db::models::{Role, Tenant, TenantMember};
use roomler_ai_remote_control::models::{
    Agent, OverlayBlock, OverlayBlockState, OverlayNetwork, OverlayNode, OverlayPolicy,
    TunnelClient,
};
use serde::{Serialize, de::DeserializeOwned};

use super::base::{BaseDao, DaoError, DaoResult};
use super::tenant::keep_listed;

/// What a network's messages take from the row of a node's agent. `None`: the
/// row does not say it in a form this server knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentFacts {
    pub owner_user_id: Option<ObjectId>,
    pub last_seen_at: Option<DateTime>,
}

/// Why a network could not be read.
#[derive(Debug, thiserror::Error)]
pub enum Unread {
    #[error("{0}")]
    Failed(#[from] DaoError),
    /// A row that everything else depends on is not in a form this server
    /// knows. Reading again finds the same until the row or the server changes.
    #[error("a row of {collection} is not in a form this server knows: {why}")]
    OddRow {
        collection: String,
        row: Option<ObjectId>,
        why: String,
    },
}

impl From<Unread> for DaoError {
    fn from(unread: Unread) -> Self {
        match unread {
            Unread::Failed(e) => e,
            Unread::OddRow { row, .. } => DaoError::Validation(format!("{unread} (row {row:?})")),
        }
    }
}

pub struct NetworkReads {
    networks: BaseDao<OverlayNetwork>,
    nodes: BaseDao<OverlayNode>,
    policies: BaseDao<OverlayPolicy>,
    agents: BaseDao<Agent>,
    tunnel_clients: BaseDao<TunnelClient>,
    members: BaseDao<TenantMember>,
    roles: BaseDao<Role>,
    blocks: BaseDao<OverlayBlock>,
    tenants: BaseDao<Tenant>,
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
            blocks: BaseDao::on_the_primary(db, OverlayBlock::COLLECTION),
            tenants: BaseDao::on_the_primary(db, Tenant::COLLECTION),
        }
    }

    pub async fn network(&self, network_id: ObjectId) -> Result<OverlayNetwork, Unread> {
        let rows = whole_rows(&self.networks, doc! { "_id": network_id }, doc! {}).await?;
        Ok(rows.into_iter().next().ok_or(DaoError::NotFound)?)
    }

    /// The network's live nodes, oldest first. A node row that does not decode
    /// is an error for the network, as in every other listing of its nodes: a
    /// list without it would say that the device has gone.
    pub async fn nodes(
        &self,
        tenant_id: ObjectId,
        network_id: ObjectId,
    ) -> Result<Vec<OverlayNode>, Unread> {
        whole_rows(
            &self.nodes,
            doc! { "tenant_id": tenant_id, "network_id": network_id, "deleted_at": null },
            doc! { "created_at": 1 },
        )
        .await
    }

    /// The tenant's live policies, newest first.
    pub async fn policies(&self, tenant_id: ObjectId) -> Result<Vec<OverlayPolicy>, Unread> {
        whole_rows(
            &self.policies,
            doc! { "tenant_id": tenant_id, "deleted_at": null },
            doc! { "created_at": -1 },
        )
        .await
    }

    /// The network's assigned ranges in the order of its address space
    /// ([`super::overlay_block::OverlayBlockDao::find_assigned_for_network_ordered`]
    /// says why by `seq`). None for a network from before the registry.
    pub async fn blocks(&self, network_id: ObjectId) -> DaoResult<Vec<String>> {
        let assigned = bson::to_bson(&OverlayBlockState::Assigned)?;
        let of_it = doc! { "network_id": network_id, "state": assigned };
        let mut rows = fields(&self.blocks, of_it, doc! { "seq": 1, "cidr": 1 }).await?;
        // One from before `seq` is the network's first.
        rows.sort_by_key(|row| row.get("seq").and_then(whole).unwrap_or_default());
        Ok(rows
            .iter()
            .filter_map(|row| picked(row, "cidr", |cidr| cidr.as_str().map(str::to_string)))
            .collect())
    }

    /// The org's MagicDNS suffix and upstreams. No suffix, or no org: off.
    pub async fn magic_dns(&self, tenant_id: ObjectId) -> DaoResult<(Option<String>, Vec<String>)> {
        let used = doc! { "settings.magic_dns_domain": 1, "settings.magic_dns_nameservers": 1 };
        let rows = fields(&self.tenants, doc! { "_id": tenant_id }, used).await?;
        let Some(settings) = rows
            .first()
            .and_then(|row| row.get_document("settings").ok())
        else {
            return Ok((None, Vec::new()));
        };
        let domain = settings.get_str("magic_dns_domain").ok();
        let servers = settings.get_array("magic_dns_nameservers").ok();
        let servers = servers.into_iter().flatten().filter_map(Bson::as_str);
        Ok((
            domain.map(str::to_string),
            servers.map(str::to_string).collect(),
        ))
    }

    /// Who owns each of these agents and when it was last heard, by its id. An
    /// id with no row is not in the answer. No query for an empty list.
    pub async fn agents(&self, ids: &[ObjectId]) -> DaoResult<HashMap<ObjectId, AgentFacts>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let used = doc! { "owner_user_id": 1, "last_seen_at": 1 };
        let rows = fields(&self.agents, doc! { "_id": { "$in": ids } }, used).await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let facts = AgentFacts {
                    owner_user_id: picked(row, "owner_user_id", Bson::as_object_id),
                    last_seen_at: picked(row, "last_seen_at", Bson::as_datetime).copied(),
                };
                Some((picked(row, "_id", Bson::as_object_id)?, facts))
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
        let of_them = doc! { "_id": { "$in": ids } };
        let rows = fields(&self.tunnel_clients, of_them, doc! { "owner_user_id": 1 }).await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let owner = picked(row, "owner_user_id", Bson::as_object_id)?;
                Some((picked(row, "_id", Bson::as_object_id)?, owner))
            })
            .collect())
    }

    /// The roles that each of `users` holds in the tenant, for those that are
    /// its members: who is not one is not in the answer (FR-163). Of the ids in
    /// a member's row only roles that the tenant has count, as for
    /// [`super::tenant::TenantDao::member_live_role_ids_in`]. A member whose
    /// roles are not a list of ids counts as no member.
    pub async fn roles_held(
        &self,
        tenant_id: ObjectId,
        users: &[ObjectId],
    ) -> DaoResult<HashMap<ObjectId, Vec<ObjectId>>> {
        if users.is_empty() {
            return Ok(HashMap::new());
        }
        let (roles, members) = futures::future::try_join(
            fields(
                &self.roles,
                doc! { "tenant_id": tenant_id },
                doc! { "_id": 1 },
            ),
            fields(
                &self.members,
                doc! { "tenant_id": tenant_id, "user_id": { "$in": users } },
                doc! { "user_id": 1, "role_ids": 1 },
            ),
        )
        .await?;
        let live = roles
            .iter()
            .filter_map(|role| picked(role, "_id", Bson::as_object_id))
            .collect();
        let ids = |listed: &Bson| {
            let listed = listed.as_array()?.iter();
            listed.map(Bson::as_object_id).collect::<Option<Vec<_>>>()
        };
        Ok(members
            .iter()
            .filter_map(|member| {
                // A row from before the field holds none.
                let held = if member.contains_key("role_ids") {
                    picked(member, "role_ids", ids)?
                } else {
                    Vec::new()
                };
                let user = picked(member, "user_id", Bson::as_object_id)?;
                Some((user, keep_listed(held, &live)))
            })
            .collect())
    }
}

/// The `used` fields of the rows that match, each as it is stored. It fails
/// when the query does, and for no row's content.
async fn fields<T>(dao: &BaseDao<T>, matching: Document, used: Document) -> DaoResult<Vec<Document>>
where
    T: Serialize + DeserializeOwned + Unpin + Send + Sync,
{
    let rows = dao.collection().clone_with_type::<Document>();
    Ok(rows
        .find(matching)
        .projection(used)
        .await?
        .try_collect()
        .await?)
}

/// The rows that match, each of them whole, or which of them is not.
async fn whole_rows<T>(
    dao: &BaseDao<T>,
    matching: Document,
    sort: Document,
) -> Result<Vec<T>, Unread>
where
    T: Serialize + DeserializeOwned + Unpin + Send + Sync,
{
    let rows = dao.collection().clone_with_type::<RawDocumentBuf>();
    let found = rows.find(matching).sort(sort).await;
    let mut found = found.map_err(DaoError::from)?;
    let mut all = Vec::new();
    while let Some(row) = found.try_next().await.map_err(DaoError::from)? {
        let whole = bson::from_slice(row.as_bytes()).map_err(|e| Unread::OddRow {
            collection: rows.name().to_string(),
            row: row.get_object_id("_id").ok(),
            why: e.to_string(),
        })?;
        all.push(whole);
    }
    Ok(all)
}

/// A whole number, however the row stores it.
fn whole(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        _ => None,
    }
}

/// `field` of a row, or `None` with a warning that names the row.
fn picked<'a, V>(
    row: &'a Document,
    field: &str,
    known: impl Fn(&'a Bson) -> Option<V>,
) -> Option<V> {
    let value = row.get(field).and_then(known);
    if value.is_none() {
        tracing::warn!(
            row = ?row.get("_id"),
            field,
            "overlay: a field of a device's row, its owner's or a role's is not in a form this server knows; it counts as not there"
        );
    }
    value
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
            ("blocks", reads.blocks(id).await.is_err()),
            ("magic_dns", reads.magic_dns(id).await.is_err()),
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
