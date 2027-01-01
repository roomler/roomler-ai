// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5600 — whether a piece of work met a database that is away.
//!
//! Most of what a device says is written down by code that logs a failed write and goes
//! on, and some of that code cannot tell a database that is away from a row that is not
//! there. So it is noticed here, where each of the driver's errors becomes a
//! [`DaoError`](super::base::DaoError), for the task that asked for it ([`noticing`]).
//! What the task spawns is not seen.

use std::cell::Cell;

use mongodb::error::{Error, ErrorKind, WriteFailure};

tokio::task_local! {
    static MET: Cell<bool>;
}

/// Runs `work`, in which [`take`] says what was met.
pub async fn noticing<F: Future>(work: F) -> F::Output {
    MET.scope(Cell::new(false), work).await
}

/// Whether a database that is away was met since the last time this was asked. `false`
/// outside [`noticing`].
pub fn take() -> bool {
    MET.try_with(Cell::take).unwrap_or(false)
}

pub(super) fn note(e: &Error) {
    if is_away(e) {
        let _ = MET.try_with(|met| met.set(true));
    }
}

/// A server that is no primary, or stops or starts, says so with one of these codes (the
/// driver's own lists, which it keeps to itself).
const NO_PRIMARY: [i32; 8] = [10107, 13435, 10058, 11600, 11602, 13436, 189, 91];

/// The database is away: no server was found, the connection to it was lost, or it is no
/// primary now. Every row is as far away as any other then. A refusal that is about one
/// row (a key that is taken, a record that does not decode) is none of these.
pub fn is_away(e: &Error) -> bool {
    match &*e.kind {
        ErrorKind::ServerSelection { .. }
        | ErrorKind::Io(_)
        | ErrorKind::ConnectionPoolCleared { .. } => true,
        ErrorKind::Command(c) => NO_PRIMARY.contains(&c.code),
        ErrorKind::Write(WriteFailure::WriteConcernError(w)) => NO_PRIMARY.contains(&w.code),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dao::base::{DaoError, DaoResult};
    use std::time::Duration;

    async fn from_nobody() -> DaoResult<()> {
        // Nobody listens there, and nobody is waited for.
        let mut options = mongodb::options::ClientOptions::parse("mongodb://127.0.0.1:9")
            .await
            .unwrap();
        options.server_selection_timeout = Some(Duration::from_millis(50));
        let db = mongodb::Client::with_options(options)
            .unwrap()
            .database("d");
        db.run_command(bson::doc! { "ping": 1 }).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_database_that_is_away_is_noticed_once_by_the_task_that_met_it() {
        noticing(async {
            assert!(!take(), "nothing was met yet");
            // As most handlers treat it: the error is gone with this line.
            let _ = from_nobody().await.ok();
            assert!(take());
            assert!(!take(), "it was asked");
            tokio::spawn(async { from_nobody().await.unwrap_err() })
                .await
                .unwrap();
            assert!(!take(), "another task met it");
        })
        .await;
        let _ = from_nobody().await;
        assert!(!take(), "nobody notices outside");
    }

    #[tokio::test]
    async fn a_fault_of_one_row_is_no_database_that_is_away() {
        noticing(async {
            let broken = bson::from_document::<u8>(bson::doc! {}).unwrap_err();
            let _ = DaoError::from(Error::from(broken));
            let _ = DaoError::from(Error::custom("anything else"));
            assert!(!take());
            let lost = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            let _ = DaoError::from(Error::from(lost));
            assert!(take());
        })
        .await;
    }
}
