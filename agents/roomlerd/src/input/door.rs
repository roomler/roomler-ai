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
use super::{Frame, InputMsg};

/// How many keys and buttons one session has down at most; the next press is
/// refused. A full keyboard and a mouse have fewer.
pub(super) const DOWN_MOST: usize = 256;

/// How long motion that goes on coming waits for an edge sent before it.
pub(super) const WAIT_MOST: Duration = Duration::from_millis(400);

/// How many messages wait at most. Motion behind one edge is one, and so are
/// wheel steps, unless the two take turns.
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
        if edge < self.edge {
            return if wheel { vec![msg] } else { Vec::new() };
        }
        if let Some(n) = n {
            self.counted.first_time(n, KNOWN);
        }
        let mut out = Vec::new();
        if edge > self.edge {
            let since = *self.since.get_or_insert(now);
            if now.saturating_duration_since(since) < WAIT_MOST && self.waiting.len() < WAITING_MOST
            {
                self.wait(edge, msg);
                return out;
            }
            // The edge is late: motion goes on without it.
            out = self.waits_no_more();
            self.edge = self.edge.max(edge);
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
        let known = if edge > self.edge { KNOWN } else { KNOWN_LATE };
        for &(n, x, y) in counts {
            if self.counted.first_time(n, known) {
                dx = dx.saturating_add(x);
                dy = dy.saturating_add(y);
            }
        }
        if (dx, dy) != (0, 0) {
            out.push(InputMsg::MouseRel { dx, dy });
        }
        out.push(msg);
        // It is late, and the pointer was already where the person moved it
        // after this edge.
        if let Some((behind, place)) = &self.place
            && *behind == edge
        {
            out.push(place.clone());
        }
        self.edge = self.edge.max(edge);
        for (behind, msg) in std::mem::take(&mut self.waiting) {
            if behind > self.edge {
                self.waiting.push((behind, msg));
            } else if behind == self.edge {
                self.goes_on(behind, msg, &mut out);
            }
        }
        if self.waiting.is_empty() {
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
                    *dx = dx.saturating_add(*x);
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
                ) if mode == same => {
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
        self.since = None;
        let mut out = Vec::new();
        for (edge, msg) in std::mem::take(&mut self.waiting) {
            self.edge = self.edge.max(edge);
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
            return past(msg);
        }
        let pressed = Held::pressed_by(&msg);
        if pressed.is_some_and(|held| self.down.len() >= DOWN_MOST && !self.down.contains(&held)) {
            return false;
        }
        let taken = within(msg);
        if taken {
            self.down.extend(pressed);
        }
        taken
    }

    /// Everything it has down was let go.
    pub(super) fn all_let_go(&mut self) {
        self.down.clear();
    }
}

/// How many numbers back the door knows whether a count came. A press it still
/// waits for names the counts of the 100 ms before it (`COUNTS_NAMED_MS`, the
/// viewer's), and up to [`WAIT_MOST`] of motion came since: 250 numbers at a
/// move every 2 ms, 500 at one every ms.
const KNOWN: u64 = 512;

/// The same for a press that motion went on without. It may come any time
/// later, and what was lost long before then the person has made up for: this
/// is a second at a move every 8 ms.
const KNOWN_LATE: u64 = 128;

/// Which numbers came: the newest, and a bit for each of the [`KNOWN`] up to
/// it, number `n` in word `n / 64`, round and round. The one word more is the
/// newest's, while it fills.
#[derive(Default)]
struct Numbers {
    newest: u64,
    came: [u64; KNOWN as usize / 64 + 1],
}

impl Numbers {
    /// `n` comes: whether for the first time. A number `known` or more behind
    /// the newest is taken for one that came: counts that stay missing are
    /// better than counts that move the pointer twice.
    fn first_time(&mut self, n: u64, known: u64) -> bool {
        let words = self.came.len() as u64;
        if n > self.newest {
            // Each word the newest enters still holds those of a round ago.
            let (from, to) = (self.newest / 64, n / 64);
            for word in from + 1..=to.min(from + words) {
                self.came[(word % words) as usize] = 0;
            }
            self.newest = n;
        } else if self.newest - n >= known {
            return false;
        }
        let word = &mut self.came[(n / 64 % words) as usize];
        let bit = 1u64 << (n % 64);
        let first = *word & bit == 0;
        *word |= bit;
        first
    }
}
