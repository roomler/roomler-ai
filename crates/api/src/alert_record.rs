// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #3959 — a record of the server's alerts that outlives its log.
//!
//! A log line with an `alert` field says that something a person should know
//! about happened, and its value names what. A busy pod's log keeps such a
//! line for hours, and a roll ends the log. So each of them is also one row of
//! [`COLLECTION`], for 30 days, and "how often, since when" is a count there.
//!
//! **Every call site is seen, and none does anything for it.** [`Alerts::layer`]
//! is a `tracing` layer beside the one that prints the log, and it reads the
//! field itself. It has its own filter: a `RUST_LOG` that silences a line does
//! not silence its record.
//!
//! **An alert never waits for its record.** The layer only notes it in memory,
//! under a lock held for that. [`Alerts::write_to`]'s task writes what is noted
//! each [`WRITE_EVERY`]. While the database does not answer, what was noted
//! stays, and it is bounded: of one name [`ROWS`] rows a write, and the rest
//! in one more row that says how many (`n`). So the sum of `n` is the count,
//! however many there were.
//!
//! **A row holds a name, a time and ids, and nothing else.** An id is an
//! ObjectId the line carries, under the line's own field name. No text of the
//! line goes in, since an error's text can hold an address, and no id of a
//! person ([`is_a_persons`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bson::{DateTime, Document, doc, oid::ObjectId};
use mongodb::{Database, error::ErrorKind};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// `{ _id, name, ts, n, ids? }`, 30 days (`crates/db/src/indexes.rs`).
pub const COLLECTION: &str = "server_alerts";

/// How often what was noted is written.
pub const WRITE_EVERY: Duration = Duration::from_secs(15);

/// The rows of its own one name gets in one write.
pub const ROWS: usize = 5;

/// The names held at once. They are constants of the code, a few dozen.
const NAMES: usize = 200;

/// The most a stopping pod waits for its last write.
const LAST_WRITE_WITHIN: Duration = Duration::from_secs(1);

/// What one name was noted with since the last write.
#[derive(Default)]
struct Noted {
    rows: Vec<Document>,
    /// How many more than `rows` there were, and when the last of them was.
    more: i64,
    last: Option<DateTime>,
}

/// The alerts noted and not yet written. A clone is the same one.
#[derive(Clone, Default)]
pub struct Alerts {
    noted: Arc<Mutex<BTreeMap<String, Noted>>>,
    /// The rows of a write the database did not confirm.
    unwritten: Arc<tokio::sync::Mutex<Vec<Document>>>,
}

impl Alerts {
    /// The layer that notes every event with an `alert` field, at every
    /// level but TRACE, which would have each crate's trace lines asked for.
    pub fn layer<S>(&self) -> impl Layer<S> + use<S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let has_name = filter_fn(|line| line.is_event() && line.fields().field("alert").is_some())
            .with_max_level_hint(LevelFilter::DEBUG);
        Noting(self.clone()).with_filter(has_name)
    }

    fn note(&self, name: String, ids: Document) {
        let mut noted = self.noted.lock().unwrap_or_else(PoisonError::into_inner);
        if noted.len() >= NAMES && !noted.contains_key(&name) {
            return;
        }
        let of_name = noted.entry(name.clone()).or_default();
        let now = DateTime::now();
        if of_name.rows.len() < ROWS {
            let mut row = doc! { "_id": ObjectId::new(), "name": name, "ts": now, "n": 1_i64 };
            if !ids.is_empty() {
                row.insert("ids", ids);
            }
            of_name.rows.push(row);
        } else {
            of_name.more += 1;
            of_name.last = Some(now);
        }
    }

    /// The rows of what was noted, which is then noted no more.
    fn take(&self) -> Vec<Document> {
        let noted = {
            let mut noted = self.noted.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *noted)
        };
        let mut rows = Vec::new();
        for (name, of_name) in noted {
            rows.extend(of_name.rows);
            if let Some(last) = of_name.last {
                let rest = doc! {
                    "_id": ObjectId::new(), "name": name, "ts": last, "n": of_name.more,
                };
                rows.push(rest);
            }
        }
        rows
    }

    /// Write what was noted. A row that was not confirmed is written by the
    /// next call, under the `_id` it has, so it is there once.
    pub async fn write(&self, db: &Database) -> Result<(), mongodb::error::Error> {
        let all = db.collection::<Document>(COLLECTION);
        let mut unwritten = self.unwritten.lock().await;
        // Twice: what an earlier write left, then what was noted since.
        for _ in 0..2 {
            if unwritten.is_empty() {
                *unwritten = self.take();
            }
            if unwritten.is_empty() {
                break;
            }
            match all.insert_many(unwritten.iter()).ordered(false).await {
                Err(e) if !all_there(&e) => return Err(e),
                _ => unwritten.clear(),
            }
        }
        Ok(())
    }

    /// Write to `db` each [`WRITE_EVERY`], for the life of the process.
    pub fn write_to(&self, db: Database) {
        let alerts = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(WRITE_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(e) = alerts.write(&db).await {
                    tracing::warn!(%e, "the record of alerts was not written; the next write has it");
                }
            }
        });
    }

    /// The rows a write left unconfirmed.
    pub async fn unwritten(&self) -> Vec<Document> {
        self.unwritten.lock().await.clone()
    }

    /// The last write of a pod that stops.
    pub async fn write_the_last(&self, db: &Database) {
        let _ = tokio::time::timeout(LAST_WRITE_WITHIN, self.write(db)).await;
    }
}

/// Whether all an insert was refused for is that its rows are there: an
/// earlier one wrote them, and its answer did not come.
fn all_there(e: &mongodb::error::Error) -> bool {
    match e.kind.as_ref() {
        ErrorKind::InsertMany(refused) => {
            refused.write_concern_error.is_none()
                && refused
                    .write_errors
                    .as_ref()
                    .is_some_and(|rows| rows.iter().all(|row| row.code == 11000))
        }
        _ => false,
    }
}

struct Noting(Alerts);

impl<S: Subscriber> Layer<S> for Noting {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut line = Line::default();
        event.record(&mut line);
        if let Some(name) = line.name {
            self.0.note(name, line.ids);
        }
    }
}

/// What a row takes from a line.
#[derive(Default)]
struct Line {
    name: Option<String>,
    ids: Document,
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "alert" {
            self.name = Some(value.to_string());
        } else if !is_a_persons(field.name())
            && let Some(id) = id_in(value)
        {
            self.ids.insert(field.name(), id);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // `?` quotes a string, `%` does not.
        let text = format!("{value:?}");
        self.record_str(field, text.trim_matches('"'));
    }
}

/// A person's id stays out of the record: the org, the room and the time lead
/// to the person, for as long as those rows are kept.
fn is_a_persons(field: &str) -> bool {
    field.starts_with("user")
}

/// The id a field's value is, or that its `Debug` holds (`ObjectId("…")`).
fn id_in(value: &str) -> Option<ObjectId> {
    let hex = match value.split_once("ObjectId(\"") {
        Some((_, rest)) => rest.split('"').next()?,
        None => value,
    };
    ObjectId::parse_str(hex).ok()
}
