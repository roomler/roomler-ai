// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use bson::{DateTime, oid::ObjectId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invite {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub tenant_id: ObjectId,
    pub room_id: Option<ObjectId>,
    pub code: String,
    pub inviter_id: ObjectId,
    pub target_email: Option<String>,
    pub target_user_id: Option<ObjectId>,
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub use_count: u32,
    pub expires_at: Option<DateTime>,
    #[serde(default)]
    pub assign_role_ids: Vec<ObjectId>,
    #[serde(default)]
    pub status: InviteStatus,
    /// #5442 — who asked for a new invitation in place of this one, lately
    /// (`InviteDao::record_ask` keeps it short). ⚠️ Whoever holds the code can
    /// read the invite's public answers: this list belongs in none of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<InviteAsk>,
    pub created_at: DateTime,
    pub updated_at: DateTime,
}

/// One person's request for a new invitation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteAsk {
    pub user_id: ObjectId,
    pub at: DateTime,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InviteStatus {
    #[default]
    Active,
    Expired,
    Revoked,
    Exhausted,
}

impl Invite {
    pub const COLLECTION: &'static str = "invites";
}
