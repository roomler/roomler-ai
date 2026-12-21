// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use bson::{DateTime, oid::ObjectId};
use serde::{Deserialize, Serialize};

/// FR-168 P1 — one update push to one target, as the server decided it
/// (`update_audit`): one row per target per attempt, refusals included, from
/// both roads (the web routes and the root CLI's leg). Before FR-168 a push
/// left one tracing line per request and no row, and a log line is a
/// notification, not an audit trail (`docs/permissions.md` §3).
///
/// On both roads every row of a request is written BEFORE any frame is
/// sent, in one write, a push's with [`Self::not_delivered`] reading
/// [`Self::PENDING`], and completed after the sends, so a push that left no
/// row cannot happen even when the pod dies between the two. A CLI request
/// refused as a whole, before its targets are resolved, leaves one row
/// naming the request instead ([`Self::target_named`]). A failed write is
/// logged and the push goes on, as for every other audit collection. 90-day
/// TTL on `at`, like `exec_audit`. `ROOMLER__RC__UPDATE_AUDIT=false` writes
/// no row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UpdateAuditEvent {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub tenant_id: ObjectId,
    /// [`Self::WEB`] or [`Self::CLI`].
    pub road: String,
    /// The person the push acts for: the signed-in admin on the web road,
    /// the origin device's owner on the CLI road. `None` only on a CLI
    /// request refused before it had a principal (a removed origin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ObjectId>,
    /// The CLI road's origin: the device whose root CLI asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_agent_id: Option<ObjectId>,
    /// The CLI road's correlation id (`rc:update.request`'s `request_id`),
    /// shared by every row of one request, at most [`Self::MAX_REQUEST_ID`]
    /// characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// The target device. `None` when the name resolved to no device of the
    /// org (`not_found`), or the request was refused before its targets were
    /// resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ObjectId>,
    /// The CLI road: the target as the request named it, at most
    /// [`Self::MAX_NAMED`] characters. A probe of foreign ids leaves this.
    /// The one row of a request refused as a whole names the request:
    /// `(N named) a, b, …`, cut at the same bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_named: Option<String>,
    /// The pinned release, if any, at most [`Self::MAX_PIN`] characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// The web road's `force`: the admin overrode the pin guard. Never set
    /// on the CLI road, which has no `force`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// The deadline the frame carried, in seconds. `None` on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u32>,
    /// The push's id, the join to FR-67's outcome and FR-156's word. `None`
    /// on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_id: Option<String>,
    /// A live socket of the device's on the deciding pod took the frame.
    #[serde(default)]
    pub delivered: bool,
    /// While the send has not completed the row, [`Self::PENDING`]; then,
    /// when `delivered` is false, `offline` or `other_pod`. `None` on a
    /// delivered push and on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_delivered: Option<String>,
    /// Whether the device waits for its live work before it installs.
    #[serde(default)]
    pub waits: bool,
    /// Why nothing was sent to the target, as the result's code: a refusal,
    /// or, on the CLI road, [`Self::UP_TO_DATE`] (the device already runs the
    /// pinned release), which is not one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_code: Option<String>,
    pub at: DateTime,
    /// When the send completed the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime>,
}

impl UpdateAuditEvent {
    pub const COLLECTION: &'static str = "update_audit";

    /// How long a row is kept, from `at`: 90 days, like `exec_audit`.
    pub const TTL_SECS: u64 = 90 * 24 * 60 * 60;

    /// The web routes' road (`POST …/agent/{aid}/update`, `POST …/agent/update`).
    pub const WEB: &'static str = "web";
    /// The root CLI's road (`rc:update.request`).
    pub const CLI: &'static str = "cli";

    /// `not_delivered` from the insert until the send completes the row.
    pub const PENDING: &'static str = "pending";

    /// FR-168 (the operator's ruling of 2026-12-21) — `refused_code` of a CLI
    /// target whose pin is the release it already reports: nothing was sent,
    /// so the row is decided when written, never `pending`, and reads
    /// `delivered: false` with no `not_delivered`. Not a refusal: the result
    /// carries the same code, and a pinned push that restarts nobody who is
    /// current is the point.
    pub const UP_TO_DATE: &'static str = "up_to_date";

    /// The longest target name a row keeps.
    pub const MAX_NAMED: usize = 128;

    /// The longest request id a row keeps (a daemon's are 24 hex characters).
    pub const MAX_REQUEST_ID: usize = 64;

    /// The longest pin a row keeps: the CLI leg's pin grammar admits no
    /// longer one, so only a refused pin is ever cut.
    pub const MAX_PIN: usize = 32;

    /// A row of `road` for `tenant_id`, at now, with nothing decided yet.
    pub fn new(tenant_id: ObjectId, road: &str) -> Self {
        Self {
            id: None,
            tenant_id,
            road: road.to_string(),
            caller: None,
            origin_agent_id: None,
            request_id: None,
            target: None,
            target_named: None,
            pin: None,
            force: false,
            deadline_secs: None,
            push_id: None,
            delivered: false,
            not_delivered: None,
            waits: false,
            refused_code: None,
            at: DateTime::now(),
            completed_at: None,
        }
    }

    /// A target name clamped to [`Self::MAX_NAMED`] characters.
    pub fn clamp_named(named: &str) -> String {
        Self::clamp(named, Self::MAX_NAMED)
    }

    /// `s` kept to `max` characters, with `…` after a cut. Reads no further
    /// than the cut, so a frame's 8 MiB string costs what it keeps.
    pub fn clamp(s: &str, max: usize) -> String {
        match s.char_indices().nth(max) {
            None => s.to_string(),
            Some((cut, _)) => {
                let mut kept = s[..cut].to_string();
                kept.push('…');
                kept
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row with nothing decided carries no outcome keys, and a long name is
    /// clamped, so a request naming junk cannot grow a row without bound.
    #[test]
    fn a_new_row_is_bare_and_a_long_name_is_clamped() {
        let row = UpdateAuditEvent::new(ObjectId::new(), UpdateAuditEvent::CLI);
        let doc = bson::to_document(&row).unwrap();
        for absent in [
            "_id",
            "caller",
            "target",
            "pin",
            "force",
            "push_id",
            "not_delivered",
            "refused_code",
            "completed_at",
        ] {
            assert!(!doc.contains_key(absent), "{absent}: {doc}");
        }
        assert_eq!(doc.get_str("road").unwrap(), "cli");
        assert!(!doc.get_bool("delivered").unwrap());

        let long = "x".repeat(500);
        let clamped = UpdateAuditEvent::clamp_named(&long);
        assert_eq!(clamped.chars().count(), UpdateAuditEvent::MAX_NAMED + 1);
        assert_eq!(UpdateAuditEvent::clamp_named("winhost-a"), "winhost-a");

        // A bound counts characters, never bytes, and cuts on one.
        assert_eq!(UpdateAuditEvent::clamp("ééé", 2), "éé…");
        assert_eq!(UpdateAuditEvent::clamp("ab", 2), "ab");
    }
}
