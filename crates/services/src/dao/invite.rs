// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use bson::{DateTime, doc, oid::ObjectId};
use mongodb::Database;
use roomler_ai_db::models::{Invite, InviteStatus};

use super::base::{BaseDao, DaoError, DaoResult, PaginatedResult, PaginationParams};

pub struct InviteDao {
    pub base: BaseDao<Invite>,
}

/// Why nobody can redeem an invite any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteEnd {
    Expired,
    Revoked,
    Exhausted,
}

impl std::fmt::Display for InviteEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            InviteEnd::Expired => "Invite has expired",
            InviteEnd::Revoked => "Invite has been revoked",
            InviteEnd::Exhausted => "Invite has been fully used",
        })
    }
}

/// How long one person's request for a new invitation counts: they are not
/// passed on again before it is over, and it takes one of [`ASKS_MAX`] places.
const ASK_WINDOW_MS: i64 = 24 * 3600 * 1000;
/// How many people may ask for one invite within [`ASK_WINDOW_MS`].
pub const ASKS_MAX: usize = 20;
/// How many invites of one org one person may ask about within [`ASK_WINDOW_MS`].
/// Invites are never deleted, and someone who once managed them can hold many
/// codes.
pub const ASKS_PER_PERSON: u64 = 5;

/// What became of a request for a new invitation ([`InviteDao::record_ask`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskOutcome {
    Recorded,
    /// This person asked within the window: nobody is told again.
    AskedAlready,
    /// [`ASKS_MAX`] other people asked within the window, or this person asked
    /// about [`ASKS_PER_PERSON`] other invites of the org.
    TooMany,
}

pub struct CreateInviteParams {
    pub target_email: Option<String>,
    pub max_uses: Option<u32>,
    pub expires_in_hours: Option<u64>,
    pub assign_role_ids: Vec<ObjectId>,
}

impl InviteDao {
    pub fn new(db: &Database) -> Self {
        Self {
            base: BaseDao::new(db, Invite::COLLECTION),
        }
    }

    pub async fn create(
        &self,
        tenant_id: ObjectId,
        inviter_id: ObjectId,
        params: CreateInviteParams,
    ) -> DaoResult<Invite> {
        let code = nanoid::nanoid!(21);
        let now = DateTime::now();

        let max_uses = if params.target_email.is_some() {
            Some(1)
        } else {
            params.max_uses
        };

        let expires_at = params.expires_in_hours.map(|hours| {
            let millis = now.timestamp_millis() + (hours as i64 * 3600 * 1000);
            DateTime::from_millis(millis)
        });

        let invite = Invite {
            id: None,
            tenant_id,
            room_id: None,
            code,
            inviter_id,
            target_email: params.target_email,
            target_user_id: None,
            max_uses,
            use_count: 0,
            expires_at,
            assign_role_ids: params.assign_role_ids,
            status: InviteStatus::Active,
            asks: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        let id = self.base.insert_one(&invite).await?;
        self.base.find_by_id(id).await
    }

    pub async fn find_by_code(&self, code: &str) -> DaoResult<Invite> {
        self.base
            .find_one(doc! { "code": code })
            .await?
            .ok_or(DaoError::NotFound)
    }

    /// FR-11: `q` = escaped-regex over code/target_email; `status` = exact
    /// match on the snake_case enum string; `sort` maps a route-whitelisted
    /// key (default: created_at desc, today's order). `_id` tiebreak keeps
    /// pages disjoint.
    pub async fn list_by_tenant(
        &self,
        tenant_id: ObjectId,
        params: &PaginationParams,
        q: Option<&str>,
        status: Option<&str>,
        sort: Option<&str>,
        desc: bool,
    ) -> DaoResult<PaginatedResult<Invite>> {
        let mut filter = doc! { "tenant_id": tenant_id };
        if let Some(q) = q.map(str::trim).filter(|q| !q.is_empty()) {
            let escaped = super::base::escape_regex(q);
            filter.insert(
                "$or",
                vec![
                    doc! { "code": { "$regex": &escaped, "$options": "i" } },
                    doc! { "target_email": { "$regex": &escaped, "$options": "i" } },
                ],
            );
        }
        if let Some(s) = status.map(str::trim).filter(|s| !s.is_empty()) {
            filter.insert("status", s);
        }
        let dir = if desc { -1 } else { 1 };
        let sort_doc = match sort {
            Some("target_email") => doc! { "target_email": dir, "_id": dir },
            Some("status") => doc! { "status": dir, "_id": dir },
            Some("created_at") => doc! { "created_at": dir, "_id": dir },
            _ => doc! { "created_at": -1, "_id": -1 },
        };
        self.base
            .find_paginated(filter, Some(sort_doc), params)
            .await
    }

    /// Atomically increment use_count. Returns the updated invite if successful.
    /// Fails if use_count >= max_uses (invite exhausted).
    pub async fn increment_use_count(&self, invite_id: ObjectId) -> DaoResult<Invite> {
        use mongodb::options::FindOneAndUpdateOptions;
        use mongodb::options::ReturnDocument;

        // Atomic: only increment if status is Active and use_count < max_uses (or max_uses is null)
        let filter = doc! {
            "_id": invite_id,
            "status": "active",
            "$or": [
                { "max_uses": null },
                { "$expr": { "$lt": ["$use_count", "$max_uses"] } },
            ],
        };

        let update = doc! {
            "$inc": { "use_count": 1_i32 },
            "$set": { "updated_at": DateTime::now() },
        };

        let options = FindOneAndUpdateOptions::builder()
            .return_document(ReturnDocument::After)
            .build();

        let invite = self
            .base
            .collection()
            .find_one_and_update(filter, update)
            .with_options(options)
            .await
            .map_err(DaoError::Mongo)?
            .ok_or_else(|| {
                DaoError::Validation(
                    "Invite cannot be used (exhausted, expired, or revoked)".to_string(),
                )
            })?;

        // Auto-set status to Exhausted when use_count >= max_uses
        if let Some(max) = invite.max_uses
            && invite.use_count >= max
        {
            // Only while it still is: a use given back meanwhile
            // ([`Self::release_use`]) must not leave it exhausted for good.
            let _ = self
                .base
                .update_one(
                    doc! {
                        "_id": invite_id,
                        "status": "active",
                        "$expr": { "$gte": ["$use_count", "$max_uses"] },
                    },
                    doc! { "$set": { "status": "exhausted" } },
                )
                .await;
        }

        Ok(invite)
    }

    /// Give back a use [`Self::increment_use_count`] claimed, when the
    /// membership it was for could not be written. One atomic update: the
    /// invite it exhausted is active again, a revoked one stays revoked.
    pub async fn release_use(&self, invite_id: ObjectId) -> DaoResult<()> {
        self.base
            .collection()
            .update_one(
                doc! { "_id": invite_id, "use_count": { "$gt": 0 } },
                vec![doc! { "$set": {
                    "use_count": { "$subtract": ["$use_count", 1_i32] },
                    "status": { "$cond": [
                        { "$eq": ["$status", "exhausted"] }, "active", "$status",
                    ] },
                    "updated_at": DateTime::now(),
                } }],
            )
            .await?;
        Ok(())
    }

    pub async fn revoke(&self, invite_id: ObjectId, tenant_id: ObjectId) -> DaoResult<bool> {
        self.base
            .update_one(
                doc! { "_id": invite_id, "tenant_id": tenant_id },
                doc! { "$set": { "status": "revoked" } },
            )
            .await
    }

    /// Whether `user_id` asked for a new invitation within the window.
    pub fn asked_lately(invite: &Invite, user_id: ObjectId) -> bool {
        let since = DateTime::now().timestamp_millis() - ASK_WINDOW_MS;
        invite
            .asks
            .iter()
            .any(|a| a.user_id == user_id && a.at.timestamp_millis() > since)
    }

    /// Record that `user_id` asks for a new invitation in place of this one:
    /// once within the window, and at most [`ASKS_MAX`] people.
    ///
    /// One atomic update that also drops what the window is past, so two pods
    /// asked at once cannot both record, and the list stays bounded.
    /// [`ASKS_PER_PERSON`] is about the person's other invites, which one update
    /// cannot hold: it is counted before, and again after, when a burst that all
    /// passed the first count is taken back.
    pub async fn record_ask(
        &self,
        tenant_id: ObjectId,
        invite_id: ObjectId,
        user_id: ObjectId,
    ) -> DaoResult<AskOutcome> {
        let now = DateTime::now();
        let since = DateTime::from_millis(now.timestamp_millis() - ASK_WINDOW_MS);
        let others = doc! {
            "tenant_id": tenant_id,
            "_id": { "$ne": invite_id },
            "asks": { "$elemMatch": { "user_id": user_id, "at": { "$gt": since } } },
        };
        let asked_enough = async || {
            self.base
                .collection()
                .count_documents(others.clone())
                .await
                .map(|n| n >= ASKS_PER_PERSON)
                .map_err(DaoError::Mongo)
        };
        if asked_enough().await? {
            let invite = self.base.find_by_id(invite_id).await?;
            return Ok(if Self::asked_lately(&invite, user_id) {
                AskOutcome::AskedAlready
            } else {
                AskOutcome::TooMany
            });
        }
        let recent = doc! { "$filter": {
            "input": { "$ifNull": ["$asks", []] },
            "as": "ask",
            "cond": { "$gt": ["$$ask.at", since] },
        } };
        let filter = doc! {
            "_id": invite_id,
            "$expr": { "$let": {
                "vars": { "recent": recent.clone() },
                "in": { "$and": [
                    { "$not": [{ "$in": [user_id, "$$recent.user_id"] }] },
                    { "$lt": [{ "$size": "$$recent" }, ASKS_MAX as i32] },
                ] },
            } },
        };
        let update = vec![doc! { "$set": { "asks": { "$concatArrays": [
            recent,
            [{ "user_id": user_id, "at": now }],
        ] } } }];
        let recorded = self
            .base
            .collection()
            .find_one_and_update(filter, update)
            .await
            .map_err(DaoError::Mongo)?;
        if recorded.is_some() {
            // An error here must not leave the function: the record stands, and
            // with nobody told it would read as sent for a day. One request past
            // the limit is the smaller harm.
            let over = asked_enough().await.unwrap_or(false);
            if over && self.forget_ask(invite_id, user_id).await.is_ok() {
                return Ok(AskOutcome::TooMany);
            }
            return Ok(AskOutcome::Recorded);
        }
        // Refused by one of the two, and the row says which. A read that lags
        // behind the update shows neither, and then nothing is claimed.
        let invite = self.base.find_by_id(invite_id).await?;
        let recent = invite.asks.iter().filter(|a| a.at > since);
        if Self::asked_lately(&invite, user_id) {
            Ok(AskOutcome::AskedAlready)
        } else if recent.count() >= ASKS_MAX {
            Ok(AskOutcome::TooMany)
        } else {
            Err(DaoError::Conflict(
                "Your request could not be recorded: try again".to_string(),
            ))
        }
    }

    /// Take back what [`Self::record_ask`] recorded, for a request nobody heard
    /// of: the person may ask again.
    pub async fn forget_ask(&self, invite_id: ObjectId, user_id: ObjectId) -> DaoResult<bool> {
        self.base
            .update_one(
                doc! { "_id": invite_id },
                doc! { "$pull": { "asks": { "user_id": user_id } } },
            )
            .await
    }

    /// Validate that an invite is still usable.
    pub fn validate(&self, invite: &Invite) -> DaoResult<()> {
        match Self::ended(invite) {
            Some(end) => Err(DaoError::Validation(end.to_string())),
            None => Ok(()),
        }
    }

    /// Why nobody can redeem this invite any more; `None` while it is usable.
    /// ⚠️ The stored status alone does not say: nothing writes `expired`, so an
    /// invite past its day still reads `active`.
    pub fn ended(invite: &Invite) -> Option<InviteEnd> {
        match invite.status {
            InviteStatus::Active => {}
            InviteStatus::Revoked => return Some(InviteEnd::Revoked),
            InviteStatus::Exhausted => return Some(InviteEnd::Exhausted),
            InviteStatus::Expired => return Some(InviteEnd::Expired),
        }

        // Check expiry
        if let Some(expires_at) = invite.expires_at
            && DateTime::now().timestamp_millis() > expires_at.timestamp_millis()
        {
            return Some(InviteEnd::Expired);
        }

        // Check use count
        if let Some(max) = invite.max_uses
            && invite.use_count >= max
        {
            return Some(InviteEnd::Exhausted);
        }

        None
    }
}
