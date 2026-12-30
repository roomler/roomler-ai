// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5056, #5059 — which server processes are running, and when one that is
//! gone was last alive.
//!
//! A pod that exits leaves rows open behind it: the analytics row of each of
//! its sockets, and the call session of each person on one. Whoever ends
//! those rows has to know that the process is gone, and when it was last
//! there. `roomler:pod-alive:*` says neither: the record expires with the
//! process, taking the time with it, and a Redis outage empties it for every
//! pod at once. So each process keeps one record in the database too:
//!
//! | Field | What |
//! |---|---|
//! | `_id` | the process's epoch ([`PodIdentity::epoch`]). A pod id is a node's address, which the next process on it takes over |
//! | `pod` | its pod id |
//! | `started_at`, `seen_at` | its first and its last beat, one each [`BEAT`], by the database's clock |
//! | `stopped_at` | set by an orderly stop ([`stop`]) |
//! | `asked_at` | set by a pod that found it silent; the next beat takes it off again |
//!
//! **A process is gone** when it stopped, or when BOTH stores have lost it:
//! no beat for [`SILENT_FOR`], and Redis answers that the pod's record is
//! absent or another process's. One of the two is enough to be running: a
//! pod whose writes to the database wait is slow, not gone. An error is not
//! an answer: while Redis does not say, nothing is decided. A server that
//! runs without Redis goes by the beats alone.
//!
//! **And it was asked.** Right after the database was away, the first pod to
//! reach it finds every other one silent, though their beats are seconds
//! away. So a silence counts only once it was seen while the database
//! answers: the pod that finds it writes `asked_at`, and only a process that
//! has not answered with a beat for [`ANSWERS_WITHIN`] is gone.
//!
//! The record goes 30 days after its last beat; the rows it speaks for are
//! ended minutes after it.

use std::collections::HashMap;
use std::time::Duration;

use bson::{Bson, DateTime, Document, doc};
use futures::TryStreamExt;
use mongodb::Collection;
use tracing::{debug, warn};

use super::directory::pod_alive_key;
use super::identity::PodIdentity;
use crate::Core;

/// The collection.
pub const POD_PROCESSES: &str = "pod_processes";

/// How often a process says it is running.
pub const BEAT: Duration = Duration::from_secs(15);

/// No beat for this long, and Redis has lost it too: gone. Twelve beats, and
/// four times what Redis keeps a pod's record.
pub const SILENT_FOR: Duration = Duration::from_secs(180);

/// A process that has not beaten for this long is asked, long before
/// [`SILENT_FOR`] is over, so that asking delays nobody's end.
const ASKED_AFTER: Duration = Duration::from_secs(60);

/// How long a process that was asked has for its next beat: the pause between
/// two, the most one may take, and as much again.
const ANSWERS_WITHIN: Duration = Duration::from_secs(50);

/// The most one beat may take. A beat the database took and answered too late
/// is only a beat.
const BEAT_WITHIN: Duration = Duration::from_secs(10);

/// The most the last word of a stopping pod may take: every second of a stop
/// is a second its node serves nothing.
const STOP_WITHIN: Duration = Duration::from_secs(2);

/// What is known of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    Running,
    /// Its beats stopped, and it was not asked long enough ago or Redis does
    /// not say: nothing is decided.
    Unknown,
    /// It is gone: its last sign of life, and how long ago that was.
    Gone {
        last_seen: DateTime,
        silent: Duration,
    },
}

/// What is known of the process now on a pod, for a row that names no process
/// on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnPod {
    /// One is running there, since then.
    Since(DateTime),
    /// No process of that pod is running anywhere.
    Nobody,
    Unknown,
}

fn records(core: &Core) -> Collection<Document> {
    core.db.collection(POD_PROCESSES)
}

fn millis(of: Duration) -> i64 {
    i64::try_from(of.as_millis()).unwrap_or(i64::MAX)
}

/// One beat of `pod`'s process, or its last word.
async fn beat(rows: &Collection<Document>, pod: &PodIdentity, stopping: bool, within: Duration) {
    let mut set = doc! {
        "pod": { "$literal": &pod.pod_id },
        "started_at": { "$ifNull": [ "$started_at", "$$NOW" ] },
        "seen_at": "$$NOW",
    };
    if stopping {
        set.insert("stopped_at", "$$NOW");
    }
    let beaten = vec![doc! { "$set": set }, doc! { "$unset": "asked_at" }];
    let write = rows
        .update_one(doc! { "_id": &pod.epoch }, beaten)
        .upsert(true);
    match tokio::time::timeout(within, async { write.await }).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!(%e, stopping, "pod process: this pod's beat was not written"),
        Err(_) => warn!(
            stopping,
            within_ms = millis(within),
            "pod process: this pod's beat had no answer in time"
        ),
    }
}

/// Put this process on record, and keep it there for as long as it runs. The
/// first beat is awaited: a socket opened after this names a process the
/// other pods can look up.
pub async fn start(core: &Core) {
    let (rows, pod) = (records(core), core.pod.clone());
    beat(&rows, &pod, false, BEAT_WITHIN).await;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(BEAT).await;
            beat(&rows, &pod, false, BEAT_WITHIN).await;
        }
    });
}

/// This process is stopping: what it leaves open may be ended from now on.
pub async fn stop(core: &Core) {
    beat(&records(core), &core.pod, true, STOP_WITHIN).await;
}

/// What is known of each process of `epochs`. One that is not on record is
/// not in the answer.
pub async fn lives(
    core: &Core,
    epochs: Vec<String>,
) -> Result<HashMap<String, Life>, mongodb::error::Error> {
    let mut lives = HashMap::new();
    if epochs.is_empty() {
        return Ok(lives);
    }
    let mut found = records(core)
        .aggregate(vec![
            doc! { "$match": { "_id": { "$in": epochs } } },
            doc! { "$set": { "last_seen": { "$ifNull": [ "$stopped_at", "$seen_at" ] } } },
            doc! { "$set": {
                "silent_ms": { "$subtract": [ "$$NOW", "$last_seen" ] },
                "asked_ms": { "$subtract": [ "$$NOW", "$asked_at" ] },
            } },
        ])
        .await?;
    while let Some(record) = found.try_next().await? {
        if let Ok(epoch) = record.get_str("_id") {
            let life = life_of(core, epoch, &record).await;
            lives.insert(epoch.to_string(), life);
        }
    }
    Ok(lives)
}

async fn life_of(core: &Core, epoch: &str, record: &Document) -> Life {
    if epoch == core.pod.epoch {
        return Life::Running;
    }
    let (Ok(pod), Ok(last_seen), Ok(silent_ms)) = (
        record.get_str("pod"),
        record.get_datetime("last_seen"),
        record.get_i64("silent_ms"),
    ) else {
        return Life::Unknown;
    };
    let silent = Duration::from_millis(u64::try_from(silent_ms).unwrap_or(0));
    let gone = Life::Gone {
        last_seen: *last_seen,
        silent,
    };
    if record.get_datetime("stopped_at").is_ok() {
        return gone;
    }
    let asked = record
        .get_i64("asked_ms")
        .ok()
        .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or(0)));
    if asked.is_none() && silent >= ASKED_AFTER {
        ask(core, epoch, last_seen).await;
    }
    if silent < SILENT_FOR {
        return Life::Running;
    }
    if asked.is_none_or(|since| since < ANSWERS_WITHIN) {
        return Life::Unknown;
    }
    let Some(directory) = &core.cluster_directory else {
        return gone;
    };
    match directory.get(&pod_alive_key(pod)).await {
        Ok(Some(origin)) if origin == format!("{pod}/{epoch}") => Life::Running,
        Ok(_) => gone,
        Err(e) => {
            debug!(%pod, %epoch, %e, "pod process: Redis does not say whether it runs");
            Life::Unknown
        }
    }
}

/// Ask a silent process for a beat, unless one came since `last_seen`. A write
/// that fails is tried again by the next look.
async fn ask(core: &Core, epoch: &str, last_seen: &DateTime) {
    let silent = doc! { "_id": epoch, "seen_at": last_seen, "asked_at": Bson::Null };
    let asked = vec![doc! { "$set": { "asked_at": "$$NOW" } }];
    if let Err(e) = records(core).update_one(silent, asked).await {
        debug!(%epoch, %e, "pod process: a silent one could not be asked");
    }
}

/// When the oldest process that runs, or may, began, this one included
/// (#5328): a socket opened before that is on none of them. One that went
/// less than `back_within` ago counts too: its pages are on their way back.
pub async fn oldest_began(
    core: &Core,
    back_within: Duration,
) -> Result<Option<DateTime>, mongodb::error::Error> {
    let on_record: Vec<Document> = records(core)
        .find(doc! {})
        .projection(doc! { "started_at": 1 })
        .await?
        .try_collect()
        .await?;
    let began: HashMap<String, DateTime> = on_record
        .iter()
        .filter_map(|r| {
            let epoch = r.get_str("_id").ok()?.to_string();
            Some((epoch, *r.get_datetime("started_at").ok()?))
        })
        .collect();
    let lives = lives(core, began.keys().cloned().collect()).await?;
    Ok(began
        .into_iter()
        .filter(|(epoch, _)| match lives.get(epoch) {
            Some(Life::Gone { silent, .. }) => *silent < back_within,
            _ => true,
        })
        .map(|(_, began)| began)
        .min())
}

/// What is known of the process now on `pod`: the running one on record, else
/// what Redis says. A server from before this record keeps only Redis's.
pub async fn on_pod(core: &Core, pod: &str) -> Result<OnPod, mongodb::error::Error> {
    let mut running = records(core)
        .aggregate(vec![
            doc! { "$match": {
                "pod": pod,
                "stopped_at": Bson::Null,
                "$expr": { "$lt": [
                    { "$subtract": [ "$$NOW", "$seen_at" ] },
                    millis(SILENT_FOR),
                ] },
            } },
            doc! { "$sort": { "started_at": -1 } },
            doc! { "$limit": 1 },
        ])
        .await?;
    if let Some(record) = running.try_next().await? {
        return Ok(match record.get_datetime("started_at") {
            Ok(since) => OnPod::Since(*since),
            Err(_) => OnPod::Unknown,
        });
    }
    let Some(directory) = &core.cluster_directory else {
        return Ok(OnPod::Unknown);
    };
    Ok(match directory.get(&pod_alive_key(pod)).await {
        Ok(None) => OnPod::Nobody,
        Ok(Some(_)) => OnPod::Unknown,
        Err(e) => {
            debug!(%pod, %e, "pod process: Redis does not say whether the pod runs");
            OnPod::Unknown
        }
    })
}
