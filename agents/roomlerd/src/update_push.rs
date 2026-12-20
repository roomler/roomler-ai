// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-168 — the daemon's half of `roomler update push`: the waiters parked on
//! a `rc:update.response`.
//!
//! The CLI asks over the system socket (`Request::UpdatePush`, refused on the
//! person socket), the daemon relays `rc:update.request` over its own control
//! socket, and the answer arrives on the WS receive path, where only the
//! daemon can catch it. The same shape as `crate::exec`'s waiters for
//! `rc:rpc.response`, with its own map: the two answers carry different
//! payloads.

use std::collections::HashMap;

use roomler_ai_remote_control::models::UpdatePushResult;
use tokio::sync::oneshot;

/// The server's answer to one request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatePushAnswer {
    pub refused: Option<String>,
    pub reason: Option<String>,
    pub results: Vec<UpdatePushResult>,
}

type PendingMap = std::sync::Mutex<HashMap<String, oneshot::Sender<UpdatePushAnswer>>>;

fn pending() -> &'static PendingMap {
    static PENDING: std::sync::OnceLock<PendingMap> = std::sync::OnceLock::new();
    PENDING.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn lock_pending()
-> std::sync::MutexGuard<'static, HashMap<String, oneshot::Sender<UpdatePushAnswer>>> {
    match pending().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Park a slot for `request_id` BEFORE the request is sent, or a fast answer
/// would arrive with nowhere to go. Dropping the guard deregisters it.
pub fn expect_response(request_id: &str) -> (PendingGuard, oneshot::Receiver<UpdatePushAnswer>) {
    let (tx, rx) = oneshot::channel();
    lock_pending().insert(request_id.to_string(), tx);
    (
        PendingGuard {
            request_id: request_id.to_string(),
        },
        rx,
    )
}

/// Deregisters its request id on drop, so a caller that gave up leaves no
/// slot behind.
pub struct PendingGuard {
    request_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock_pending().remove(&self.request_id);
    }
}

/// Hand a `rc:update.response` to whoever is parked on it. `false`: that
/// caller already gave up.
pub fn deliver_response(request_id: &str, answer: UpdatePushAnswer) -> bool {
    match lock_pending().remove(request_id) {
        Some(tx) => tx.send(answer).is_ok(),
        None => false,
    }
}

/// The wire row → the LocalAPI's leaf row, field by field and exhaustive: a
/// field the server adds must be decided here, not dropped by a default.
pub fn row_for_cli(r: UpdatePushResult) -> tunnel_core::localapi::UpdatePushRow {
    let UpdatePushResult {
        target,
        agent_id,
        name,
        delivered,
        not_delivered,
        waits,
        push_id,
        deadline_secs,
        refused,
        reason,
    } = r;
    tunnel_core::localapi::UpdatePushRow {
        target,
        agent_id,
        name,
        delivered,
        not_delivered,
        waits,
        push_id,
        deadline_secs,
        refused,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer reaches its waiter once; a second answer, or one for a
    /// caller that gave up, reaches nobody.
    #[tokio::test]
    async fn an_answer_reaches_its_waiter_once() {
        let (guard, rx) = expect_response("fr168-a");
        let answer = UpdatePushAnswer {
            refused: Some("disabled".into()),
            reason: Some("off".into()),
            results: Vec::new(),
        };
        assert!(deliver_response("fr168-a", answer.clone()));
        assert_eq!(rx.await.unwrap(), answer);
        assert!(!deliver_response("fr168-a", answer.clone()));
        drop(guard);

        let (guard, _rx) = expect_response("fr168-b");
        drop(guard);
        assert!(
            !deliver_response("fr168-b", answer),
            "a caller that gave up"
        );
    }

    /// The wire row and the CLI's row serialise alike.
    #[test]
    fn the_cli_row_reads_like_the_wire_row() {
        let wire = UpdatePushResult {
            target: "winhost-a".into(),
            agent_id: Some("6750a1b2c3d4e5f6a7b8c9d0".into()),
            name: Some("winhost-a".into()),
            delivered: false,
            not_delivered: Some("other_pod".into()),
            waits: false,
            push_id: Some("6750a1b2c3d4e5f6a7b8c9d1".into()),
            deadline_secs: Some(25_200),
            refused: Some("x".into()),
            reason: Some("y".into()),
        };
        let lite = row_for_cli(wire.clone());
        assert_eq!(
            serde_json::to_value(&wire).unwrap(),
            serde_json::to_value(&lite).unwrap()
        );
    }
}
