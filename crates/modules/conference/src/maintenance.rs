// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Call-state maintenance: the startup stale-call reset and the orphaned
//! call-session closer.
//!
//! FR-69 P4 — the reset ran inline in the host's `main.rs` under the startup
//! lease; it is now the module's leader-gated startup job. The closer lived in
//! the host's `stats_rollup.rs`; it is conference's because it closes
//! conference's rows (`call_sessions`, member call sessions), and the host's
//! rollup loop still calls it every cycle through the composition.

use bson::{Bson, DateTime, Document, doc, oid::ObjectId};
use futures::TryStreamExt;
use roomler_core::cluster::{
    identity::epoch_of,
    process::{Life, lives},
};
use tracing::{debug, info, warn};

use crate::ConferenceState;

/// No call can be active at server startup: end every `in_progress` room
/// (stamping `actual_end_time` and clearing the call-instance pointer — a
/// duration derived from a crashed room's doc was wrong otherwise), then
/// close the matching call sessions and dangling member sessions.
pub async fn stale_call_reset(state: &ConferenceState) -> anyhow::Result<()> {
    let rooms_coll = state.db.collection::<Document>("rooms");
    let result = rooms_coll
        .update_many(
            doc! { "conference_status": "in_progress" },
            doc! {
                "$set": {
                    "conference_status": "ended",
                    "participant_count": 0_i32,
                    "actual_end_time": DateTime::now(),
                },
                "$unset": { "current_call_id": "" },
            },
        )
        .await
        .ok();
    if let Some(res) = result
        && res.modified_count > 0
    {
        info!(
            "Cleaned up {} stale calls (all in_progress reset to ended)",
            res.modified_count
        );
    }
    // Close the matching call_sessions docs + dangling member sessions
    // (same closer the rollup task runs every cycle).
    let (calls, sessions) = close_orphaned_call_state(state).await;
    if calls > 0 || sessions > 0 {
        info!(
            calls,
            sessions, "startup orphan sweep closed stale call state"
        );
    }
    Ok(())
}

/// Stats PR-2 — close orphaned call state: `call_sessions` still open
/// whose room is no longer `in_progress`, and member sessions still open
/// in such rooms (a pod crash has no leave moment; the startup stale-reset
/// only runs on boot, this runs every rollup cycle). Durations are stamped
/// with the close time — bounded error ≤ one cycle. Returns
/// `(calls_closed, member_docs_touched)`.
pub async fn close_orphaned_call_state(state: &ConferenceState) -> (u64, u64) {
    let in_progress = state
        .db
        .collection::<Document>("rooms")
        .distinct("_id", doc! { "conference_status": "in_progress" })
        .await;
    // #5332 — a failed read is no empty list: `$nin: []` is every room, and the
    // two writes below would close every running call. The next cycle asks again.
    let in_progress: Vec<Bson> = match in_progress {
        Ok(rooms) => rooms,
        Err(e) => {
            warn!(%e, "orphan sweep: the rooms with a call could not be read, nothing is closed");
            return (0, 0);
        }
    };
    let now = DateTime::now();
    let calls = state
        .db
        .collection::<Document>(roomler_ai_services::dao::stats::CALL_SESSIONS)
        .update_many(
            doc! { "ended_at": Bson::Null, "room_id": { "$nin": in_progress.clone() } },
            doc! { "$set": { "ended_at": now, "end_reason": "stale_reset" } },
        )
        .await
        .map(|r| r.modified_count)
        .unwrap_or_else(|e| {
            debug!(%e, "orphan sweep: call close failed");
            0
        });
    let now_b = Bson::DateTime(now);
    let sessions = state
        .db
        .collection::<Document>("room_members")
        .update_many(
            doc! { "sessions.left_at": Bson::Null, "room_id": { "$nin": in_progress } },
            vec![doc! { "$set": {
                "sessions": { "$map": { "input": "$sessions", "as": "s", "in": {
                    "$cond": [
                        { "$eq": [ "$$s.left_at", null ] },
                        { "$mergeObjects": [ "$$s", {
                            "left_at": now_b.clone(),
                            "duration": { "$toLong": { "$divide": [
                                { "$subtract": [ now_b.clone(), "$$s.joined_at" ] },
                                1000,
                            ] } },
                        } ] },
                        "$$s",
                    ]
                }}},
                "updated_at": now_b.clone(),
            }}],
        )
        .await
        .map(|r| r.modified_count)
        .unwrap_or_else(|e| {
            debug!(%e, "orphan sweep: session close failed");
            0
        });
    if calls > 0 || sessions > 0 {
        info!(calls, sessions, "orphaned call state closed");
    }
    (calls, sessions)
}

/// How often each pod looks for the call sessions of one that is gone.
pub const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// An open session of a call in progress: whose, on which connection, since
/// when.
struct OpenSession {
    room_id: ObjectId,
    user_id: ObjectId,
    connection_id: String,
    joined_at: DateTime,
}

/// The sessions open in the calls in progress. One with no connection id (an
/// older client's join) names no socket, so nothing says its pod is gone: the
/// boot's reset is what ends it.
async fn open_sessions(state: &ConferenceState) -> Result<Vec<OpenSession>, mongodb::error::Error> {
    let in_progress: Vec<Bson> = state
        .db
        .collection::<Document>("rooms")
        .distinct("_id", doc! { "conference_status": "in_progress" })
        .await?;
    if in_progress.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = state
        .db
        .collection::<Document>("room_members")
        .aggregate(vec![
            doc! { "$match": { "room_id": { "$in": in_progress }, "sessions.left_at": Bson::Null } },
            doc! { "$unwind": "$sessions" },
            doc! { "$match": { "sessions.left_at": Bson::Null } },
            doc! { "$project": {
                "room_id": 1,
                "user_id": 1,
                "connection_id": "$sessions.connection_id",
                "joined_at": "$sessions.joined_at",
            } },
        ])
        .await?;
    let mut open = Vec::new();
    while let Some(row) = rows.try_next().await? {
        if let (Ok(room_id), Ok(user_id), Ok(connection_id), Ok(joined_at)) = (
            row.get_object_id("room_id"),
            row.get_object_id("user_id"),
            row.get_str("connection_id"),
            row.get_datetime("joined_at"),
        ) {
            open.push(OpenSession {
                room_id,
                user_id,
                connection_id: connection_id.to_string(),
                joined_at: *joined_at,
            });
        }
    }
    Ok(open)
}

/// #5056 — the leaves a pod that is gone never made: a dying pod runs no
/// socket's close, so each person on one kept an open session in their call,
/// which held its count up and the call in progress for as long as no boot
/// took the startup lease. Every session whose connection a gone process held
/// (`roomler_core::cluster::process`) leaves now, as its socket's close would
/// have had it leave: the person's media on another pod, the session, the
/// count, and the call itself when nobody else is in it. The session ends at
/// the pod's last sign of life.
///
/// The process must have been gone for [`crate::call::ORPHANED_AFTER`]: the
/// pages of a pod that stopped take seconds to come back and join again, and
/// a call that ends under them would put them out of it. A person who is back
/// by then has a session of their new socket, and stays.
///
/// A leave is several writes, and a run can end between two of them. What such
/// a run leaves behind has no open session, so each run also finishes the
/// calls it finds so (`call::finish_cut_leaves`).
///
/// Returns how many sessions this pod ended. Two pods at once end each once.
pub async fn end_call_sessions_of_gone_pods(state: &ConferenceState) -> anyhow::Result<u64> {
    let open = open_sessions(state).await?;
    let mut epochs: Vec<String> = open
        .iter()
        .filter_map(|s| epoch_of(&s.connection_id).map(str::to_string))
        .collect();
    epochs.sort_unstable();
    epochs.dedup();
    let lives = lives(state, epochs).await?;

    let mut ended = 0;
    for s in open {
        let Some(Life::Gone { last_seen, silent }) =
            epoch_of(&s.connection_id).and_then(|epoch| lives.get(epoch).copied())
        else {
            continue;
        };
        if silent < crate::call::ORPHANED_AFTER {
            continue;
        }
        let connection = Some(s.connection_id.as_str());
        crate::call::close_call_media(state, s.room_id, s.user_id, connection).await;
        let at = last_seen.max(s.joined_at);
        match crate::call::finalize_call_leave_at(state, s.room_id, s.user_id, connection, at).await
        {
            Ok(_) => ended += 1,
            // The next run finds it still open.
            Err(e) => warn!(
                room = %s.room_id, connection_id = %s.connection_id, %e,
                "a gone pod's call session could not be ended"
            ),
        }
    }
    if ended > 0 {
        info!(ended, "call sessions of pods that are gone: ended");
    }
    let finished = crate::call::finish_cut_leaves(state)
        .await
        .map_err(|e| anyhow::anyhow!("the calls nobody is left in: {e}"))?;
    if finished > 0 {
        info!(finished, "calls a cut leave left in progress: ended");
    }
    Ok(ended)
}
