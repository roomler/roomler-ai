// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5466 — what of a direct session's video waits behind the frame its send task
//! writes, how long that one has waited, and the gate that asks both (the media
//! path `queue_time`).
//!
//! The gate never waits for the send task: where the two meet, it keeps its
//! last answer (FR-167 D28, no lock on the encode path).

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::encode::rate_profile::{carried_queue_bytes, direct_gate_trips};

/// A frame's bytes, and when the pump handed it over.
#[derive(Debug, Clone, Copy)]
struct Handed {
    len: usize,
    at: Instant,
}

/// What waits behind the frame that is leaving, and how long that one has. That
/// frame's own bytes are not in it: however large it is, the next one made
/// smaller, or not made, brings it to the viewer no sooner.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Waits {
    pub bytes: usize,
    pub ms: f64,
}

/// One heartbeat's window of the gate, and its budget now.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Bytes; `None` where no rate was measured lately, so nothing bounds it.
    pub budget: Option<usize>,
    /// How often the gate shut, and the longest wait it read, ms.
    pub shut: u32,
    pub ms: u64,
}

/// `22500B:3x:412ms`, or `none:0x:12ms` with no budget.
impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.budget {
            Some(b) => write!(f, "{b}B")?,
            None => f.write_str("none")?,
        }
        write!(f, ":{}x:{}ms", self.shut, self.ms)
    }
}

/// One session's video on its way out: its send task writes it, its pump's gate
/// and its heartbeat read it.
#[derive(Debug)]
pub struct Waiting {
    /// The frame the send task is writing.
    writing: Mutex<Option<Handed>>,
    /// The gate's last answer, and its window for the heartbeat.
    last: AtomicBool,
    budget: AtomicUsize,
    shut: AtomicU32,
    most_ms: AtomicU64,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for Waiting {
    fn default() -> Self {
        Self {
            writing: Mutex::default(),
            last: AtomicBool::new(false),
            budget: AtomicUsize::new(usize::MAX),
            shut: AtomicU32::new(0),
            most_ms: AtomicU64::new(0),
        }
    }
}

impl Waiting {
    /// The send task begins to write a frame of `len` that was handed over
    /// `at`; it is written, or given up, when the guard goes.
    pub fn writing(&self, len: usize, at: Instant) -> Writing<'_> {
        *held(&self.writing) = Some(Handed { len, at });
        Writing(self)
    }

    /// The gate at one pass: whether a direct session makes no picture now,
    /// because `budget` bytes or more wait and the frame before them has
    /// waited `bound_ms`. `ledger`: the bytes handed over that SCTP has not
    /// taken. A budget of `usize::MAX` never shuts it.
    pub fn shuts(&self, ledger: usize, budget: usize, bound_ms: u64, now: Instant) -> bool {
        self.budget.store(budget, Relaxed);
        let Ok(writing) = self.writing.try_lock().map(|w| *w) else {
            return self.last.load(Relaxed);
        };
        let waits = writing.map_or(Waits::default(), |f| Waits {
            bytes: ledger.saturating_sub(f.len),
            ms: now.saturating_duration_since(f.at).as_secs_f64() * 1e3,
        });
        self.most_ms.fetch_max(waits.ms as u64, Relaxed);
        let shuts = direct_gate_trips(waits.bytes, budget, usize::MAX, waits.ms, bound_ms);
        let was = self.last.swap(shuts, Relaxed);
        self.shut.fetch_add(u32::from(shuts && !was), Relaxed);
        shuts
    }

    /// [`Self::shuts`] at the budget of a path that carries `carried_bps` under
    /// `ceiling_bps` ([`carried_queue_bytes`]).
    pub fn shuts_at(
        &self,
        ledger: usize,
        ceiling_bps: u32,
        carried_bps: Option<u32>,
        bound_ms: u64,
        now: Instant,
    ) -> bool {
        let budget = carried_queue_bytes(ceiling_bps, carried_bps, bound_ms);
        self.shuts(ledger, budget, bound_ms, now)
    }

    /// The heartbeat's window, taken; the budget stays.
    pub fn take_window(&self) -> Window {
        let budget = self.budget.load(Relaxed);
        Window {
            budget: (budget != usize::MAX).then_some(budget),
            shut: self.shut.swap(0, Relaxed),
            ms: self.most_ms.swap(0, Relaxed),
        }
    }
}

/// The heartbeat's `queue_time`: [`Window`], or `off` with the path off.
pub fn word(waiting: Option<&Waiting>) -> String {
    waiting.map_or_else(|| "off".to_owned(), |w| w.take_window().to_string())
}

/// The frame under the send task's hand.
pub struct Writing<'a>(&'a Waiting);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        *held(&self.0.writing) = None;
    }
}

#[cfg(test)]
mod tests;
