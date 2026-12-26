// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5302 — how long a person's message waits for the media worker.
//!
//! One connection's messages run one after another. A request to the worker
//! that is not answered therefore holds everything the person sends behind it,
//! their leave above all. So each step that asks the worker something for a
//! person's message is one [`Question`]: it is answered within
//! [`ANSWER_WITHIN`], or it is given up and the message ends with
//! [`NotAnswered`].
//!
//! A request that is given up is not taken back, because the worker may still
//! run it. Dropping its future would leave what the worker then makes with no
//! handle on this side to close it, so the request runs on in a task of its
//! own, and what a late answer brings is dropped there. A mediasoup handle
//! closes as it drops: a late router, transport, producer or consumer ends at
//! once, and none is ever recorded.
use bson::oid::ObjectId;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{MutexGuard, oneshot, watch};
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};

/// How long one step of a person's message waits for the worker.
///
/// A page waits 10 s for the answer to what it asked (`ui/src/stores/ws.ts`
/// `waitForMessage`). The first track of a join waits for two steps: its
/// transport's connect, sent just before it, and the produce itself. For a
/// person who is alone in the call both bounds and the way there and back fit
/// into those 10 s, so the page hears from the server why its track did not
/// start. With others in the call two more steps can be ahead of these: the
/// page asks for the first of the others' tracks and reports its view before
/// its camera is open. If the worker answers none of the four, that is 12 s,
/// and the page's own wait ends first, with words of its own. A worker that is
/// well answers in milliseconds.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// How long a request that was given up may still be answered. After it the
/// task lets go of the handles it holds: a request that is never answered would
/// otherwise keep its participant's transport, and the transport's ports, for
/// the life of the process. What an even later answer brings has no handle on
/// this side: it stays in the worker until what holds it closes there, a track
/// with its transport and a transport with its router. A router has nothing
/// that holds it, and stays.
const LATE_WITHIN: Duration = Duration::from_secs(120);

/// The media worker did not answer in time. Its words are what the person
/// reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotAnswered;

impl std::fmt::Display for NotAnswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The media server did not answer in time — please try again")
    }
}

impl std::error::Error for NotAnswered {}

/// The bound the room manager's questions share.
pub(super) struct Answers {
    pub(super) within: Duration,
    /// The kind of question whose answers a test holds back, and the gate they
    /// wait at ([`Self::hold`]). Unheld outside the tests.
    held: Mutex<Option<(&'static str, watch::Receiver<()>)>>,
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            within: ANSWER_WITHIN,
            held: Mutex::default(),
        }
    }
}

impl Answers {
    /// One step of a person's message, from now: `kind` names it in the log.
    pub(super) fn question(&self, room_id: ObjectId, kind: &'static str) -> Question<'_> {
        Question {
            answers: self,
            room_id,
            kind,
            asked: Instant::now(),
        }
    }

    /// The tests' stand-in for a worker that does not answer: the answers to
    /// the questions of `kind` asked from now on come only once the returned
    /// gate is dropped. The worker itself did what it was asked, so what it
    /// made is there to be closed.
    pub(super) fn hold(&self, kind: &'static str) -> watch::Sender<()> {
        let (gate, held) = watch::channel(());
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some((kind, held));
        gate
    }

    fn gate(&self, kind: &str) -> Option<watch::Receiver<()>> {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|(held, _)| *held == kind)
            .map(|(_, gate)| gate.clone())
    }
}

/// One step of a person's message that waits for the worker. The wait for the
/// participant's turn and the wait for the answer share one bound.
pub(super) struct Question<'a> {
    answers: &'a Answers,
    room_id: ObjectId,
    kind: &'static str,
    asked: Instant,
}

impl Question<'_> {
    /// The participant's turn (`ParticipantMedia::ops`), which another command
    /// holds while the worker is asked for it.
    pub(super) async fn turn<'o>(
        &self,
        ops: &'o tokio::sync::Mutex<()>,
    ) -> Result<MutexGuard<'o, ()>, NotAnswered> {
        timeout_at(self.asked + self.answers.within, ops.lock())
            .await
            .map_err(|_| self.given_up())
    }

    /// Ask the worker, and wait for its answer until the bound.
    pub(super) async fn answer<T>(
        &self,
        request: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, NotAnswered>
    where
        T: Send + 'static,
    {
        let (room, kind, asked) = (self.room_id, self.kind, self.asked);
        let gate = self.answers.gate(kind);
        let (give, answer) = oneshot::channel();
        tokio::spawn(async move {
            let Ok(brought) = timeout_at(asked + LATE_WITHIN, request).await else {
                info!(%room, kind, took_ms = ms(asked), "the media worker never answered; its request is let go of");
                return;
            };
            if let Some(mut gate) = gate {
                while gate.changed().await.is_ok() {}
            }
            if let Err(late) = give.send(brought) {
                drop(late);
                info!(%room, kind, took_ms = ms(asked), "the media worker answered a request that was given up; what it brought is closed, not recorded");
            }
        });
        match timeout_at(asked + self.answers.within, answer).await {
            Ok(Ok(brought)) => Ok(brought),
            // Out of time, or the task ended without an answer.
            Ok(Err(_)) | Err(_) => Err(self.given_up()),
        }
    }

    /// The one warning of a question that was not answered in time.
    fn given_up(&self) -> NotAnswered {
        warn!(
            room = %self.room_id,
            kind = self.kind,
            waited_ms = ms(self.asked),
            "the media worker did not answer in time; the request is given up"
        );
        NotAnswered
    }
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}
