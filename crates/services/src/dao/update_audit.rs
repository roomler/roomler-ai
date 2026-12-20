// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-168 P1 — the update-push audit log (`update_audit`).
//!
//! One row per target per attempt, from both roads: the web routes
//! (`POST …/agent/{aid}/update`, `POST …/agent/update`) and the root CLI's
//! leg (`rc:update.request`). Refusals are rows too: a CLI origin probing
//! foreign ids, or a stale pin, leaves a trace.
//!
//! Writes are best-effort and never gate the push: the caller logs a failed
//! write and goes on, as for every other audit collection. Rows TTL out
//! after 90 days (the fleet module's index plan), matching `exec_audit`.

use bson::{DateTime, doc, oid::ObjectId};
use mongodb::Database;
use roomler_ai_db::models::UpdateAuditEvent;

use super::base::{BaseDao, DaoResult, PaginatedResult, PaginationParams};

pub struct UpdateAuditDao {
    pub base: BaseDao<UpdateAuditEvent>,
}

/// What a read of the log narrows to. Every field is optional; the org is not.
#[derive(Debug, Default, Clone)]
pub struct UpdateAuditFilter {
    /// One target device.
    pub target: Option<ObjectId>,
    /// One push, by its id.
    pub push_id: Option<String>,
    /// `web` or `cli`.
    pub road: Option<String>,
    /// One CLI origin device.
    pub origin_agent_id: Option<ObjectId>,
}

impl UpdateAuditDao {
    pub fn new(db: &Database) -> Self {
        Self {
            base: BaseDao::new(db, UpdateAuditEvent::COLLECTION),
        }
    }

    /// Record a request's rows, decided or pending, in one write. The caller
    /// sets each row's `_id`, so a pending row can be completed after its
    /// send whether or not this write answered.
    pub async fn record_many(&self, events: &[UpdateAuditEvent]) -> DaoResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        self.base.collection().insert_many(events).await?;
        Ok(())
    }

    /// Complete the pending rows of `ids` after their sends, all with one
    /// outcome: whether a live socket took the frame, why not when none did,
    /// and whether the device waits. Only a row still pending is written, so
    /// a completion never rewrites a decided one. How many it wrote.
    pub async fn complete_many(
        &self,
        ids: &[ObjectId],
        delivered: bool,
        not_delivered: Option<&str>,
        waits: bool,
    ) -> DaoResult<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let not_delivered = match not_delivered {
            Some(why) => bson::Bson::String(why.to_string()),
            None => bson::Bson::Null,
        };
        self.base
            .update_many(
                doc! {
                    "_id": { "$in": ids },
                    "not_delivered": UpdateAuditEvent::PENDING,
                },
                doc! { "$set": {
                    "delivered": delivered,
                    "not_delivered": not_delivered,
                    "waits": waits,
                    "completed_at": DateTime::now(),
                } },
            )
            .await
    }

    /// The org's rows, newest first, narrowed by `filter`.
    pub async fn list_for_tenant(
        &self,
        tenant_id: ObjectId,
        filter: &UpdateAuditFilter,
        params: &PaginationParams,
    ) -> DaoResult<PaginatedResult<UpdateAuditEvent>> {
        let mut q = doc! { "tenant_id": tenant_id };
        if let Some(t) = filter.target {
            q.insert("target", t);
        }
        if let Some(p) = &filter.push_id {
            q.insert("push_id", p.as_str());
        }
        if let Some(r) = &filter.road {
            q.insert("road", r.as_str());
        }
        if let Some(o) = filter.origin_agent_id {
            q.insert("origin_agent_id", o);
        }
        self.base
            .find_paginated(q, Some(doc! { "at": -1, "_id": -1 }), params)
            .await
    }
}
