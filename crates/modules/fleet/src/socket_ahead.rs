// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5600 — what a device has said and the server has not handled yet.
//!
//! The agent socket's task reads on while it handles a message, so that a device's ping
//! has its answer whatever the message waits for. What it reads meanwhile waits here,
//! in its order, for its turn.
//!
//! **The bound.** One connection reads no further while [`MESSAGES`] messages or
//! [`BYTES`] bytes of them wait, and then its frames stay where they were before #5600:
//! in the connection's own TCP window, which stops the device. All connections of this
//! server together have [`BYTES_OF_ALL`]. Past it a connection reads only when nothing
//! of its own waits, so each goes on as it did before, one message at a time, and a few
//! that fill their queues hold up nobody else's. A bound is looked at before a message is
//! read and not after, so the last one may go over it, by the 8 MiB that a frame may have
//! ([`roomler_core::ws::upgrade::MAX_WS_MESSAGE_BYTES`]). The bytes are counted as they
//! came; a parsed message can take more memory than that, so the bounds are an order of
//! size and no exact limit.
//!
//! Both ends are on one task, and nothing here is held across an await.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use roomler_ai_remote_control::signaling::ClientMsg;
use tokio::sync::Notify;

/// How many messages of one connection may wait. A device that nobody uses says two a
/// minute, its heartbeats, so this is two hours of it.
const MESSAGES: usize = 256;
/// How many bytes they may have, as they came.
const BYTES: usize = 1024 * 1024;
/// The same for all connections of this server. A heartbeat has a few KiB, so an outage
/// of the database in which a thousand devices each say a dozen things is far from it.
const BYTES_OF_ALL: usize = 64 * 1024 * 1024;

static WAITING_OF_ALL: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Waiting {
    messages: VecDeque<(ClientMsg, usize)>,
    bytes: usize,
    /// Nothing more will come.
    ended: bool,
}

/// One connection's messages that wait.
pub(crate) struct Ahead {
    waiting: Mutex<Waiting>,
    /// A message came, or none will.
    came: Notify,
    /// A message was taken.
    taken: Notify,
    of_all: &'static AtomicUsize,
}

impl Default for Ahead {
    fn default() -> Self {
        Self::counted_in(&WAITING_OF_ALL)
    }
}

impl Ahead {
    fn counted_in(of_all: &'static AtomicUsize) -> Self {
        Self {
            waiting: Mutex::default(),
            came: Notify::new(),
            taken: Notify::new(),
            of_all,
        }
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        // What it guards is whole after each statement.
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the connection must not read further now.
    pub fn is_full(&self) -> bool {
        let waiting = self.waiting();
        waiting.messages.len() >= MESSAGES
            || waiting.bytes >= BYTES
            || (!waiting.messages.is_empty() && self.of_all.load(Ordering::Relaxed) >= BYTES_OF_ALL)
    }

    /// Wait until the connection may read on. What makes room is its own handling, also
    /// where the bound is the one of all: with nothing of its own waiting it may read.
    pub async fn room(&self) {
        while self.is_full() {
            self.taken.notified().await;
        }
    }

    /// `message`, which came as `bytes` bytes, waits behind the others.
    pub fn put(&self, message: ClientMsg, bytes: usize) {
        let mut waiting = self.waiting();
        waiting.messages.push_back((message, bytes));
        waiting.bytes += bytes;
        self.of_all.fetch_add(bytes, Ordering::Relaxed);
        self.came.notify_one();
    }

    /// The next message in its turn, once there is one; `None` when none is left and
    /// none will come.
    pub async fn next(&self) -> Option<ClientMsg> {
        loop {
            {
                let mut waiting = self.waiting();
                if let Some((message, bytes)) = waiting.messages.pop_front() {
                    waiting.bytes -= bytes;
                    self.of_all.fetch_sub(bytes, Ordering::Relaxed);
                    self.taken.notify_one();
                    return Some(message);
                }
                if waiting.ended {
                    return None;
                }
            }
            self.came.notified().await;
        }
    }

    /// Nothing more will come. What waits is still handed out.
    pub fn end(&self) {
        self.waiting().ended = true;
        self.came.notify_one();
    }

    /// Nothing more is handed out. How many messages that drops.
    pub fn stop(&self) -> usize {
        let dropped = {
            let mut waiting = self.waiting();
            self.of_all.fetch_sub(waiting.bytes, Ordering::Relaxed);
            waiting.bytes = 0;
            waiting.messages.drain(..).count()
        };
        self.end();
        dropped
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    fn counted() -> &'static AtomicUsize {
        Box::leak(Box::default())
    }

    /// A message that names its place.
    fn said(n: usize) -> ClientMsg {
        ClientMsg::ExtauthKe2 {
            attempt_id: n.to_string(),
            ke2: String::new(),
        }
    }

    /// The place of the next message, or `None` where nothing is handed out now.
    fn next(ahead: &Ahead) -> Option<usize> {
        match ahead.next().now_or_never()?? {
            ClientMsg::ExtauthKe2 { attempt_id, .. } => attempt_id.parse().ok(),
            other => panic!("another message: {other:?}"),
        }
    }

    fn may_read(ahead: &Ahead) -> bool {
        ahead.room().now_or_never().is_some()
    }

    #[test]
    fn messages_keep_their_order_and_reading_stops_at_the_bound() {
        let ahead = Ahead::counted_in(counted());
        for n in 0..MESSAGES {
            assert!(may_read(&ahead), "room for the message {n}");
            ahead.put(said(n), 1);
        }
        assert!(!may_read(&ahead), "{MESSAGES} wait");
        assert_eq!(next(&ahead), Some(0));
        assert!(may_read(&ahead), "one was taken");
        ahead.put(said(MESSAGES), 1);
        ahead.end();
        let rest: Vec<_> = std::iter::from_fn(|| next(&ahead)).collect();
        assert_eq!(rest, (1..=MESSAGES).collect::<Vec<_>>());
        assert!(
            ahead.next().now_or_never().expect("ended").is_none(),
            "nothing waits and nothing will come"
        );
    }

    #[tokio::test]
    async fn who_waits_for_a_message_or_for_room_is_woken() {
        let ahead = Ahead::counted_in(counted());
        let put = async {
            tokio::task::yield_now().await;
            ahead.put(said(7), BYTES);
        };
        let (message, ()) = tokio::join!(ahead.next(), put);
        assert!(message.is_some());

        ahead.put(said(8), BYTES);
        assert!(ahead.is_full(), "by its bytes");
        let take = async {
            tokio::task::yield_now().await;
            ahead.next().await
        };
        let ((), message) = tokio::join!(ahead.room(), take);
        assert!(message.is_some());
    }

    /// One that fills the server's share does not stop the others: each of them reads as
    /// long as nothing of its own waits. What is dropped is given back.
    #[test]
    fn past_the_share_of_all_each_connection_has_one_message() {
        let of_all = counted();
        let greedy: Vec<_> = (0..BYTES_OF_ALL / BYTES)
            .map(|n| {
                let ahead = Ahead::counted_in(of_all);
                ahead.put(said(n), BYTES);
                ahead
            })
            .collect();
        let other = Ahead::counted_in(of_all);
        assert!(may_read(&other));
        other.put(said(0), 1);
        assert!(!may_read(&other));
        assert_eq!(next(&other), Some(0));
        assert!(may_read(&other));

        drop(greedy);
        other.put(said(1), 1);
        assert!(may_read(&other), "the share is free again");
        assert_eq!(other.stop(), 1);
        assert_eq!(next(&other), None);
        assert_eq!(of_all.load(Ordering::Relaxed), 0);
    }
}
