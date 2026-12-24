// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5149 — frames from a thread that must never wait to one that can be
//! behind: when there is no room, the oldest waiting frame goes, and the
//! newest always arrives.
//!
//! A bounded channel's `try_send` does the opposite: it refuses the new frame
//! and keeps the old one. On a desktop that then goes still nothing newer
//! comes, so the viewer stays a repaint behind until something changes. Both
//! hand-overs of a portal capture had it: PipeWire's thread to the helper's
//! writer, and the daemon's reader to its pump.

use std::collections::VecDeque;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

struct Shared<T> {
    held: Mutex<Held<T>>,
    arrived: Condvar,
}

struct Held<T> {
    /// Oldest first, `room` at most.
    waiting: VecDeque<T>,
    room: usize,
    /// The sender is gone: what waits is the last there is.
    ended: bool,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, Held<T>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The producing end. Dropping it ends the stream.
pub struct NewestSender<T>(Arc<Shared<T>>);

/// The consuming end.
pub struct NewestReceiver<T>(Arc<Shared<T>>);

/// Two ends with room for `room` values between them, one at least.
pub fn newest<T>(room: usize) -> (NewestSender<T>, NewestReceiver<T>) {
    let shared = Arc::new(Shared {
        held: Mutex::new(Held {
            waiting: VecDeque::with_capacity(room.max(1)),
            room: room.max(1),
            ended: false,
        }),
        arrived: Condvar::new(),
    });
    (NewestSender(Arc::clone(&shared)), NewestReceiver(shared))
}

impl<T> NewestSender<T> {
    /// Hand `value` over without waiting for the reader. Returns the value it
    /// pushed out, which the reader then never sees.
    pub fn send(&self, value: T) -> Option<T> {
        let pushed_out = {
            let mut held = self.0.lock();
            let full = held.waiting.len() >= held.room;
            let oldest = if full { held.waiting.pop_front() } else { None };
            held.waiting.push_back(value);
            oldest
        };
        self.0.arrived.notify_one();
        pushed_out
    }
}

impl<T> Drop for NewestSender<T> {
    fn drop(&mut self) {
        self.0.lock().ended = true;
        self.0.arrived.notify_one();
    }
}

impl<T> NewestReceiver<T> {
    /// The oldest value waiting, or the next to arrive within `wait`. The end
    /// is said once nothing waits any more, as a channel says it.
    pub fn recv_timeout(&self, wait: Duration) -> Result<T, RecvTimeoutError> {
        let (mut held, _) = self
            .0
            .arrived
            .wait_timeout_while(self.0.lock(), wait, |h| h.waiting.is_empty() && !h.ended)
            .unwrap_or_else(PoisonError::into_inner);
        match held.waiting.pop_front() {
            Some(value) => Ok(value),
            None if held.ended => Err(RecvTimeoutError::Disconnected),
            None => Err(RecvTimeoutError::Timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::ZERO;

    /// The newest values are the ones that stay, oldest of them first, and the
    /// one pushed out comes back to the sender, which counts it.
    #[test]
    fn a_full_queue_gives_up_its_oldest() {
        let (tx, rx) = newest(2);
        assert_eq!([tx.send(1), tx.send(2), tx.send(3)], [None, None, Some(1)]);
        assert_eq!(rx.recv_timeout(NOW), Ok(2));
        assert_eq!(rx.recv_timeout(NOW), Ok(3));
        assert_eq!(rx.recv_timeout(NOW), Err(RecvTimeoutError::Timeout));
        // A room of none is a room for one.
        let (tx, rx) = newest(0);
        assert_eq!([tx.send(1), tx.send(2)], [None, Some(1)]);
        assert_eq!(rx.recv_timeout(NOW), Ok(2));
    }

    /// The end comes after what was sent before it.
    #[test]
    fn the_end_follows_the_last_value() {
        let (tx, rx) = newest(1);
        tx.send(1);
        drop(tx);
        assert_eq!(rx.recv_timeout(NOW), Ok(1));
        assert_eq!(rx.recv_timeout(NOW), Err(RecvTimeoutError::Disconnected));
    }

    /// A reader already waiting is woken by a value, and by the end. What it
    /// got is heard before the next thing is sent, so each wakes it by itself.
    #[test]
    fn a_waiting_reader_is_woken() {
        const LONG: Duration = Duration::from_secs(30);
        let (tx, rx) = newest(1);
        let (says, hears) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for _ in 0..2 {
                says.send(rx.recv_timeout(LONG)).unwrap();
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        tx.send(7);
        assert_eq!(hears.recv_timeout(LONG / 2), Ok(Ok(7)));
        std::thread::sleep(Duration::from_millis(50));
        drop(tx);
        let end = Err(RecvTimeoutError::Disconnected);
        assert_eq!(hears.recv_timeout(LONG / 2), Ok(end));
        reader.join().unwrap();
    }
}
