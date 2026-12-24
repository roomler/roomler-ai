// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — one session's way into the arbiter's queue.
//!
//! A viewer sends its input on two channels, both labelled `input`, to a
//! device that says [`super::RELIABLE_KEYS`]: keys, text and buttons on one
//! that is reliable and ordered, the pointer's motion and the wheel on the old
//! one, which loses and reorders. An older viewer sends everything on the old
//! one. Both of a session's channels come through its one [`Door`], which
//! keeps three rules:
//!
//! 1. **Right first.** Only a session that may input has a door
//!    (`Arbiter::session_open`). Without one nothing is queued.
//! 2. **One bound.** A full queue takes one thing more: the release of what
//!    this session has down. Whatever is down went in within the bound, so
//!    what goes in past it is bounded too ([`DOWN_MOST`]).
//! 3. **A click keeps its position.** The two channels are read by two tasks,
//!    so motion and a button's edge can swap places on a perfect network, and
//!    a lost edge comes late. The viewer numbers each edge, and says with each
//!    motion which edge it follows ([`Frame::edge`]).
//!    - Motion from before the newest edge is dropped: it would drag what was
//!      just pressed, or move the pointer back. A position is no loss, since
//!      an absolute press or release says where it is. Counts are one, since a
//!      relative press has no position: it names the counts sent in the last
//!      moments before it ([`Frame::counts`]), and the door puts what of them
//!      did not come right ahead of it. ⚠️ Only the last moments: what was
//!      lost earlier the person has seen missing and made up for by hand, and
//!      put in now it would throw the pointer off what they aim at.
//!    - Motion from behind an edge that is not here yet waits for it, or a pen
//!      would draw on past its own release. The wheel waits too, or it would
//!      scroll what is about to be clicked. From before an edge it still
//!      scrolls: it has no newer one that makes it stale.
//!
//! ⚠️ The wait is short ([`WAIT_MOST`]): a pointer that moves must not stand
//! still for a click that is behind a long paste. The edge then comes late, at
//! its own position, and the pointer goes back to where the person has it.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::arbiter::Held;
pub(crate) fn rv(n: u32) -> bool {
    static M: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *M.get_or_init(|| std::env::var("RV_MUT").ok().and_then(|v| v.parse().ok()).unwrap_or(0)) == n
}
use super::{Frame, InputMsg};

/// How many keys and buttons one session has down at most; the next press is
/// refused. A full keyboard and a mouse have fewer.
pub(super) const DOWN_MOST: usize = 256;

/// How long motion that goes on coming waits for an edge sent before it.
pub(super) const WAIT_MOST: Duration = Duration::from_millis(400);

/// How many messages wait at most. Motion behind one edge is one.
pub(super) const WAITING_MOST: usize = 16;

/// One session's input on its way into the queue. See the module's comment.
#[derive(Default)]
pub(super) struct Door {
    /// Pressed, and in the queue or through it.
    down: HashSet<Held>,
    /// Its keys and buttons have a channel of their own, which lives.
    pub(super) keys_apart: bool,
    /// The worker is told when its reading of the host's lock moves.
    pub(super) follows_lock: bool,
    /// The newest button edge that came, or that motion went on without.
    edge: u64,
    /// Motion sent behind an edge that has not come, with that edge's number.
    waiting: Vec<(u64, InputMsg)>,
    /// Since when something waits.
    since: Option<Instant>,
    /// The newest position that went on, with the number of its edge.
    place: Option<(u64, InputMsg)>,
    /// Which counts came, or were put in ahead of the edge that named them.
    counted: Numbers,
}

impl Door {
    /// What goes to the queue now that `frame` came, in order.
    pub(super) fn in_order(&mut self, frame: Frame, now: Instant) -> Vec<InputMsg> {
        let Frame {
            msg,
            edge,
            n,
            counts,
        } = frame;
        let Some(edge) = edge else {
            return vec![msg];
        };
        let wheel = match msg {
            InputMsg::MouseWheel { .. } => true,
            InputMsg::MouseMove { .. } | InputMsg::MouseRel { .. } => false,
            _ => return self.at_the_edge(edge, msg, &counts),
        };
        if edge < self.edge && !rv(1) {
            return if wheel && !rv(2) { vec![msg] } else { Vec::new() };
        }
        if let Some(n) = n && !rv(3) {
            self.counted.first_time(n);
        }
        let mut out = Vec::new();
        if edge > self.edge && !rv(4) {
            let since = *self.since.get_or_insert(now);
            if (now.saturating_duration_since(since) < WAIT_MOST || rv(5)) && (self.waiting.len() < WAITING_MOST || rv(6))
            {
                self.wait(edge, msg);
                return out;
            }
            // The edge is late: motion goes on without it.
            out = self.waits_no_more();
            self.edge = if rv(7) { edge } else { self.edge.max(edge) };
        }
        self.goes_on(edge, msg, &mut out);
        out
    }

    /// The edge itself: ahead of it the counts it names that did not come,
    /// and right behind it what waited for it.
    fn at_the_edge(
        &mut self,
        edge: u64,
        msg: InputMsg,
        counts: &[(u64, i32, i32)],
    ) -> Vec<InputMsg> {
        let mut out = Vec::new();
        let (mut dx, mut dy) = (0i32, 0i32);
        for &(n, x, y) in counts {
            if self.counted.first_time(n) || rv(9) {
                dx = dx.saturating_add(x);
                dy = dy.saturating_add(y);
            }
        }
        if (dx, dy) != (0, 0) && !rv(8) {
            out.push(InputMsg::MouseRel { dx, dy });
        }
        out.push(msg);
        // It is late, and the pointer was already where the person moved it
        // after this edge.
        if let Some((behind, place)) = &self.place
            && (*behind == edge || rv(11))
            && !rv(10)
        {
            out.push(place.clone());
        }
        self.edge = if rv(12) { edge } else { self.edge.max(edge) };
        for (behind, msg) in std::mem::take(&mut self.waiting) {
            if behind > self.edge {
                if rv(14) {
                    continue;
                }
                self.waiting.push((behind, msg));
            } else if (behind == self.edge || rv(15)) && !rv(13) {
                self.goes_on(behind, msg, &mut out);
            }
        }
        if self.waiting.is_empty() && !rv(16) {
            self.since = None;
        }
        out
    }

    /// Motion waits: of positions the newest, of counts and wheel steps their
    /// sum.
    fn wait(&mut self, edge: u64, msg: InputMsg) {
        if let Some((n, last)) = self.waiting.last_mut()
            && *n == edge
        {
            match (last, &msg) {
                (last @ InputMsg::MouseMove { .. }, InputMsg::MouseMove { .. }) => {
                    *last = msg;
                    return;
                }
                (InputMsg::MouseRel { dx, dy }, InputMsg::MouseRel { dx: x, dy: y }) => {
                    *dx = if rv(20) { *x } else { dx.saturating_add(*x) };
                    *dy = dy.saturating_add(*y);
                    return;
                }
                (
                    InputMsg::MouseWheel { dx, dy, mode },
                    InputMsg::MouseWheel {
                        dx: x,
                        dy: y,
                        mode: same,
                    },
                ) if (mode == same || rv(22)) && !rv(21) => {
                    *dx += x;
                    *dy += y;
                    return;
                }
                _ => {}
            }
        }
        self.waiting.push((edge, msg));
    }

    /// Everything that waits goes on, without the edges it waited for.
    pub(super) fn waits_no_more(&mut self) -> Vec<InputMsg> {
        if !rv(17) {
            self.since = None;
        }
        let mut out = Vec::new();
        for (edge, msg) in std::mem::take(&mut self.waiting) {
            self.edge = if rv(18) { edge } else { self.edge.max(edge) };
            self.goes_on(edge, msg, &mut out);
        }
        out
    }

    /// Motion sent behind `edge` goes on.
    fn goes_on(&mut self, edge: u64, msg: InputMsg, out: &mut Vec<InputMsg>) {
        if matches!(msg, InputMsg::MouseMove { .. }) {
            self.place = Some((edge, msg.clone()));
        }
        out.push(msg);
    }

    /// Hands `msg` to the queue: `within` its bound, or `past` it for the
    /// release of what is down. `false` when it was dropped.
    pub(super) fn pass(
        &mut self,
        msg: InputMsg,
        within: impl FnOnce(InputMsg) -> bool,
        past: impl FnOnce(InputMsg) -> bool,
    ) -> bool {
        if let Some(held) = Held::let_go_by(&msg)
            && self.down.remove(&held)
        {
            return if rv(36) { within(msg) } else { past(msg) };
        }
        let pressed = Held::pressed_by(&msg);
        if !rv(37) && pressed.is_some_and(|held| self.down.len() >= DOWN_MOST && !self.down.contains(&held)) {
            return false;
        }
        let taken = within(msg);
        if taken || rv(38) {
            self.down.extend(pressed);
        }
        taken
    }

    /// Everything it has down was let go.
    pub(super) fn all_let_go(&mut self) {
        if !rv(27) {
            self.down.clear();
        }
    }
}

/// Which numbers came: the newest, and a bit for it and each of the 127 below.
#[derive(Default)]
struct Numbers {
    newest: u64,
    bits: u128,
}

impl Numbers {
    /// `n` comes: whether for the first time. A number too old to know is
    /// taken for one that came: counts that stay missing are better than
    /// counts that move the pointer twice.
    fn first_time(&mut self, n: u64) -> bool {
        let shift = |by: u64| u32::try_from(by).unwrap_or(u32::MAX);
        if n > self.newest {
            let older = self.bits.checked_shl(shift(n - self.newest));
            self.bits = if rv(25) { 1 } else { older.unwrap_or(0) | 1 };
            self.newest = n;
            return true;
        }
        let bit = 1u128.checked_shl(shift(self.newest - n)).unwrap_or(0);
        let first = bit & !self.bits != 0 || (rv(23) && bit == 0);
        if !rv(24) {
            self.bits |= bit;
        }
        first
    }
}
