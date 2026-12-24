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
//!    a lost edge comes a round trip late. An absolute press or release says
//!    where it is; the viewer sends the counts gathered before a relative one
//!    ahead of it on its own channel. For the motion around it the viewer
//!    numbers each edge and says with each motion which edge it follows
//!    ([`Frame::edge`]). Motion from before the newest edge is dropped, like a
//!    lost one: it would drag what was just pressed, or move the pointer back.
//!    Motion from behind an edge that is not here yet waits for it, or a pen
//!    would draw on past its own release.
//!
//! ⚠️ The wait is short ([`WAIT_MOST`]): a pointer must never stand still for a
//! click that is behind a long paste. The edge then comes late, at its own
//! position. The wheel has no number and never waits.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::arbiter::Held;
use super::{Frame, InputMsg};

/// How many keys and buttons one session has down at most; the next press is
/// refused. A full keyboard and a mouse have fewer.
pub(super) const DOWN_MOST: usize = 256;

/// How long motion waits for an edge sent before it: longer than one resend
/// takes on a slow relay.
pub(super) const WAIT_MOST: Duration = Duration::from_millis(400);

/// Motion behind how many different edges waits at most.
pub(super) const WAITING_MOST: usize = 16;

/// One session's input on its way into the queue. See the module's comment.
#[derive(Default)]
pub(super) struct Door {
    /// Pressed, and in the queue or through it.
    down: HashSet<Held>,
    /// Its keys and buttons have a channel of their own, which lives.
    pub(super) keys_apart: bool,
    /// The newest button edge that came.
    edge: u64,
    /// Motion sent behind an edge that has not come, with that edge's number.
    waiting: Vec<(u64, InputMsg)>,
    /// Since when something waits.
    since: Option<Instant>,
}

impl Door {
    /// What goes to the queue now that `frame` came, in order.
    pub(super) fn in_order(&mut self, frame: Frame, now: Instant) -> Vec<InputMsg> {
        let Frame { msg, edge } = frame;
        let Some(edge) = edge else {
            return vec![msg];
        };
        if !matches!(msg, InputMsg::MouseMove { .. } | InputMsg::MouseRel { .. }) {
            // The edge itself, and right behind it what waited for it.
            self.edge = self.edge.max(edge);
            return self.with_what_is_due(msg);
        }
        if edge < self.edge {
            return Vec::new();
        }
        if edge > self.edge {
            let since = *self.since.get_or_insert(now);
            if now.saturating_duration_since(since) < WAIT_MOST && self.waiting.len() < WAITING_MOST
            {
                self.wait(edge, msg);
                return Vec::new();
            }
            // The edge is late: motion goes on without it.
            let newest = self.waiting.iter().map(|(n, _)| *n).max();
            self.edge = edge.max(newest.unwrap_or(0));
            self.since = None;
            let mut out: Vec<_> = self.waiting.drain(..).map(|(_, m)| m).collect();
            out.push(msg);
            return out;
        }
        vec![msg]
    }

    /// Motion waits: of positions the newest, of counts their sum.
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
                _ => {}
            }
        }
        self.waiting.push((edge, msg));
    }

    fn with_what_is_due(&mut self, edge: InputMsg) -> Vec<InputMsg> {
        let mut out = vec![edge];
        let here = self.edge;
        self.waiting.retain(|(n, msg)| {
            if *n == here {
                out.push(msg.clone());
            }
            *n > here
        });
        if self.waiting.is_empty() {
            self.since = None;
        }
        out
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
