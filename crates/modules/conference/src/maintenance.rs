// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Call-state maintenance: the sessions and the calls that pods which are gone
//! leave behind, and the orphaned call-session closer.
//!
//! FR-69 P4 — the first of it, a reset of every call at a server's start, ran
//! inline in the host's `main.rs`; #5328 took it out. The closer lived in
//! the host's `stats_rollup.rs`; it is conference's because it closes
//! conference's rows (`call_sessions`, member call sessions), and the host's
//! rollup loop still calls it every cycle through the composition.

use std::collections::HashSet;

use bson::{Bson, DateTime, Document, doc, oid::ObjectId};
use futures::TryStreamExt;
use roomler_core::cluster::{
    directory::{OwnerRecord, media_key},
    identity::epoch_of,
    process::{Life, lives, oldest_began},
};
use tracing::{debug, info, warn};

use crate::ConferenceState;

/// What each pod does at its start and every minute for the calls in progress:
/// the sessions of pods that are gone end, and then the calls that no session
/// will ever end. A failure of one part does not stop the other.
pub async fn sweep_calls(state: &ConferenceState) -> anyhow::Result<()> {
    let sessions = end_call_sessions_of_gone_pods(state).await;
    let calls = end_calls_nobody_carries(state).await;
    sessions.and(calls).map(|_| ())
}

/// The `stats.call_sessions` end reason of a call that nobody carried.
const STALE: &str = "stale_reset";

/// How many of the calls it ended a run names in its log line, by their rooms.
const NAMED: usize = 20;

/// Ended calls as the log names them: the ids of the first [`NAMED`] rooms, as
/// `room = %id` prints one, and how many more there were.
fn named(rooms: &[ObjectId]) -> (String, usize) {
    let ids: Vec<String> = rooms.iter().take(NAMED).map(ObjectId::to_hex).collect();
    (ids.join(","), rooms.len().saturating_sub(NAMED))
}

/// #5328 — end the calls in progress that nobody carries. A pod's start used
/// to end EVERY call in progress, as if none could outlive a server's start:
/// with two pods, the calls of the living one too.
///
/// A call whose open sessions name their process ends with them
/// ([`end_call_sessions_of_gone_pods`]). That leaves two kinds, each begun
/// over [`crate::call::ORPHANED_AFTER`] ago ([`calls_without_a_process`]): a
/// call held only by sessions that name no process on record, and a call that
/// was started and nobody joined. One of these ends when no process that runs,
/// or may, holds its media claim ([`carried_by_their_media`]), and this one
/// does not serve it either: a claim can be lost for a moment.
///
/// What it cannot know it does not end: while the directory does not answer,
/// every such call stays, and the next minute's run asks again. Each end
/// compares the call and the count it read, so a person who is new in the call
/// by then keeps it. One who is back is not counted anew while their old
/// session is open, so who holds the calls is read again behind the claims,
/// whose answer can take seconds. Returns how many this pod ended.
pub async fn end_calls_nobody_carries(state: &ConferenceState) -> anyhow::Result<u64> {
    let calls = calls_without_a_process(state).await?;
    if calls.is_empty() {
        return Ok(0);
    }
    let carried = carried_by_their_media(state, &calls).await.map_err(|e| {
        let left = calls.len();
        anyhow::anyhow!("{left} calls no process answers for stay, their media claim unread: {e}")
    })?;
    let still = calls_without_a_process(state).await?;
    let still: HashSet<ObjectId> = still.into_iter().map(|call| call.room_id).collect();
    let mut ended = Vec::new();
    let mut failed = None;
    for call in calls {
        if carried.contains(&call.room_id)
            || state.room_manager.has_room(&call.room_id)
            || !still.contains(&call.room_id)
        {
            continue;
        }
        let this_call = doc! {
            "_id": call.room_id,
            "conference_status": "in_progress",
            "current_call_id": &call.call_id,
            "participant_count": call.count,
        };
        let end = doc! {
            "$set": {
                "conference_status": "ended",
                "participant_count": 0_i32,
                "actual_end_time": DateTime::now(),
            },
            "$unset": { "current_call_id": "" },
        };
        let rooms = state.db.collection::<Document>("rooms");
        match rooms.update_one(this_call, end).await {
            Ok(write) if write.modified_count == 0 => continue,
            Ok(_) => {}
            // The calls ended by now are in the log before the run fails.
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
        let member_ids = state
            .rooms
            .find_member_user_ids(call.room_id)
            .await
            .unwrap_or_default();
        let call_id = call.call_id.as_object_id();
        crate::call::after_the_last_left(state, call.room_id, call_id, STALE, &member_ids).await;
        ended.push(call.room_id);
    }
    if !ended.is_empty() {
        let (rooms, more) = named(&ended);
        info!(ended = ended.len(), %rooms, more, "calls nobody carries: ended");
        // The sessions left open in them, which name no process.
        close_orphaned_call_state(state).await;
    }
    match failed {
        Some(e) => Err(e.into()),
        None => Ok(ended.len() as u64),
    }
}

/// A call in progress that no session will end: its room, and what its end
/// compares.
struct LeftCall {
    room_id: ObjectId,
    call_id: Bson,
    count: Bson,
}

/// The calls in progress, begun over [`crate::call::ORPHANED_AFTER`] ago, of
/// which no open session names a process on record. A session that names none
/// (an older client's join carries no connection id) still holds its call
/// while a process runs that was there before it: the person's socket may be
/// on that one. And a room that emptied within the window is no such call: its
/// pages are on their way back, or its last leave is on its way to its end.
async fn calls_without_a_process(state: &ConferenceState) -> anyhow::Result<Vec<LeftCall>> {
    let empty_since = crate::call::empty_since_now();
    let rooms: Vec<Document> = state
        .db
        .collection::<Document>("rooms")
        .find(doc! {
            "conference_status": "in_progress",
            "actual_start_time": { "$not": { "$gt": empty_since } },
        })
        .projection(doc! { "current_call_id": 1, "participant_count": 1 })
        .await?
        .try_collect()
        .await?;
    if rooms.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<ObjectId> = rooms
        .iter()
        .filter_map(|room| room.get_object_id("_id").ok())
        .collect();
    let open_or_just_closed = vec![
        doc! { "sessions.left_at": Bson::Null },
        doc! { "sessions.left_at": { "$gt": empty_since } },
    ];
    let sessions: Vec<Document> = state
        .db
        .collection::<Document>("room_members")
        .aggregate(vec![
            doc! { "$match": { "room_id": { "$in": ids }, "$or": open_or_just_closed.clone() } },
            doc! { "$unwind": "$sessions" },
            doc! { "$match": { "$or": open_or_just_closed } },
            doc! { "$project": {
                "room_id": 1,
                "connection_id": "$sessions.connection_id",
                "joined_at": "$sessions.joined_at",
                "left_at": "$sessions.left_at",
            } },
        ])
        .await?
        .try_collect()
        .await?;
    let process_of = |s: &Document| {
        s.get_str("connection_id")
            .ok()
            .and_then(epoch_of)
            .map(str::to_string)
    };
    let mut epochs: Vec<String> = sessions.iter().filter_map(process_of).collect();
    epochs.sort_unstable();
    epochs.dedup();
    let on_record = lives(state, epochs).await?;
    let oldest_began = oldest_began(state, crate::call::ORPHANED_AFTER).await?;
    let held: HashSet<ObjectId> = sessions
        .iter()
        .filter(|s| {
            s.get_datetime("left_at").is_ok()
                || process_of(s).is_some_and(|epoch| on_record.contains_key(&epoch))
                || oldest_began.is_some_and(|began| {
                    s.get_datetime("joined_at")
                        .map_or(true, |joined| *joined >= began)
                })
        })
        .filter_map(|s| s.get_object_id("room_id").ok())
        .collect();
    Ok(rooms
        .into_iter()
        .filter_map(|room| {
            let room_id = room.get_object_id("_id").ok()?;
            (!held.contains(&room_id)).then(|| LeftCall {
                room_id,
                call_id: room.get("current_call_id").cloned().unwrap_or(Bson::Null),
                count: room.get("participant_count").cloned().unwrap_or(Bson::Null),
            })
        })
        .collect())
}

/// Which of `calls` have their media served by a process that runs, or may.
/// The claim of the process that ran on this very pod before is a dead one's,
/// and so is a claim of a process that is gone. An error is no answer. A
/// server without a directory is alone, and knows itself what it serves.
async fn carried_by_their_media(
    state: &ConferenceState,
    calls: &[LeftCall],
) -> anyhow::Result<HashSet<ObjectId>> {
    let Some(directory) = &state.cluster_directory else {
        return Ok(HashSet::new());
    };
    let keys: Vec<String> = calls
        .iter()
        .map(|call| media_key(&call.room_id.to_hex()))
        .collect();
    if keys.is_empty() {
        return Ok(HashSet::new());
    }
    let claims: Vec<(ObjectId, Option<OwnerRecord>)> = directory
        .get_many(&keys)
        .await?
        .into_iter()
        .zip(calls)
        .filter_map(|(claim, call)| Some((call.room_id, OwnerRecord::parse(&claim?))))
        .collect();
    let holders = claims
        .iter()
        .filter_map(|(_, owner)| Some(owner.as_ref()?.epoch.clone()))
        .collect();
    let lives = lives(state, holders).await?;
    Ok(claims
        .into_iter()
        .filter(|(_, owner)| {
            owner.as_ref().is_none_or(|owner| {
                let before_us = owner.pod_id == state.pod.pod_id && owner.epoch != state.pod.epoch;
                !before_us && !matches!(lives.get(&owner.epoch), Some(Life::Gone { .. }))
            })
        })
        .map(|(room_id, _)| room_id)
        .collect())
}

/// Stats PR-2 — close orphaned call state: `call_sessions` still open
/// whose room is no longer `in_progress`, and member sessions still open
/// in such rooms (a pod crash has no leave moment; this runs every rollup
/// cycle, and behind [`end_calls_nobody_carries`]). Durations are stamped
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
            doc! { "$set": { "ended_at": now, "end_reason": STALE } },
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
/// older client's join) names no socket, so nothing says its pod is gone:
/// [`end_calls_nobody_carries`] judges those.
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
