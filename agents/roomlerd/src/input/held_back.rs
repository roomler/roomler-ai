// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — what a controller lets go of while the host's lock screen or a UAC
//! prompt has the input.
//!
//! A per-user Windows worker injects into the person's own desktop. While the
//! host is locked, or input is on a secure desktop (`Observed::holds`), what it
//! injects goes nowhere, so nothing is injected. A key or a button that was
//! down when that hold began is still down on the person's desktop, and its
//! release was dropped with everything else: a held Ctrl then turned every
//! later key into a chord. So the arbiter OWES what is let go during a hold
//! and injects it when the hold is over, onto the desktop that is in front
//! again. Off Windows, and under SystemContext, no reading ever holds.
//!
//! ⚠️ The hold is polled (`lock_state::POLL_INTERVAL`), so its beginning is
//! seen late, and what was injected meanwhile may have gone nowhere too. Of
//! that, only the MODIFIERS are owed again ([`UNSEEN`]). One that did land is
//! let go twice, which does nothing; a second right-button-up would open a
//! menu, and a stuck letter changes no other key.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use tokio::sync::watch;

use super::InputMsg;
use super::arbiter::MODIFIER_CODES;
use crate::lock_state::{Observed, POLL_INTERVAL};

/// How long before a hold was seen it may have begun: a poll, and the time its
/// read takes.
const UNSEEN: Duration = POLL_INTERVAL.saturating_mul(2);

/// What a hold keeps from the person's desktop. The arbiter's worker owns the
/// one there is.
pub(super) struct HeldBack {
    /// Each session's reading of the host's lock (`lock_state::spawn_monitor`).
    rows: HashMap<ObjectId, watch::Receiver<Observed>>,
    /// Let go during a hold, in order, and by whom.
    owed: Vec<(ObjectId, InputMsg)>,
    /// The modifiers let go in the last [`UNSEEN`], by whom and when.
    lately: Vec<(Instant, ObjectId, u32)>,
    /// `watch` runs and has not said [`Self::over`] yet.
    watching: bool,
    /// Watches for the end of the hold on its own, since the session that
    /// owes may be gone by then, and its reading with it.
    watch: Box<dyn FnMut() + Send>,
}

impl HeldBack {
    pub(super) fn new(watch: impl FnMut() + Send + 'static) -> Self {
        Self {
            rows: HashMap::new(),
            owed: Vec::new(),
            lately: Vec::new(),
            watching: false,
            watch: Box::new(watch),
        }
    }

    /// `session` reads the host's lock from `row`.
    pub(super) fn row(&mut self, session: ObjectId, row: watch::Receiver<Observed>) {
        self.rows.insert(session, row);
    }

    /// `session` is gone. What it owes stays owed.
    pub(super) fn closed(&mut self, session: ObjectId) {
        self.rows.remove(&session);
    }

    /// Whether nothing of `session`'s may be injected now: a session's reading
    /// says the host is held. One whose monitor has ended keeps its last value
    /// for ever, so that value counts for its own session alone, whose close
    /// comes right after its monitor's end.
    pub(super) fn on(&self, session: ObjectId) -> bool {
        self.rows
            .iter()
            .any(|(id, row)| (*id == session || live(row)) && row.borrow().holds())
    }

    /// `releases`, let go by `session` during a hold.
    pub(super) fn owe(&mut self, session: ObjectId, releases: impl IntoIterator<Item = InputMsg>) {
        for release in releases {
            if !self.owed.iter().any(|(_, owed)| *owed == release) {
                self.owed.push((session, release));
            }
        }
        self.keep_watch();
    }

    /// `msgs` of `session` were injected: which modifiers were let go, and a
    /// key pressed again is no longer owed a release.
    pub(super) fn injected(&mut self, session: ObjectId, msgs: &[InputMsg], now: Instant) {
        for msg in msgs {
            let InputMsg::Key { code, down, .. } = msg else {
                continue;
            };
            if *down {
                self.lately.retain(|(_, _, let_go)| let_go != code);
                self.owed.retain(
                    |(_, owed)| !matches!(owed, InputMsg::Key { code: c, .. } if c == code),
                );
            } else if MODIFIER_CODES.contains(code) {
                self.lately
                    .retain(|(at, _, let_go)| now.duration_since(*at) <= UNSEEN && let_go != code);
                self.lately.push((now, session, *code));
            }
        }
    }

    /// `session`'s reading moved. A hold that began owes the modifiers let go
    /// just before it was seen.
    pub(super) fn moved(&mut self, session: ObjectId, now: Instant) {
        if !self.on(session) {
            return;
        }
        for (at, by, code) in std::mem::take(&mut self.lately) {
            if now.duration_since(at) <= UNSEEN {
                let release = InputMsg::Key {
                    code,
                    down: false,
                    mods: 0,
                };
                self.owe(by, [release]);
            }
        }
    }

    /// What is owed and can be injected now, by `session`'s reading and every
    /// other live one.
    pub(super) fn due(&mut self, session: ObjectId) -> Vec<(ObjectId, InputMsg)> {
        if self.owed.is_empty() || !self.rows.contains_key(&session) || self.on(session) {
            return Vec::new();
        }
        std::mem::take(&mut self.owed)
    }

    /// The watch read that the hold is over: what is owed, unless a session's
    /// reading holds again (or still: it may be a poll older than the
    /// watch's). Then the watch goes on.
    pub(super) fn over(&mut self) -> Vec<(ObjectId, InputMsg)> {
        self.watching = false;
        if self
            .rows
            .values()
            .any(|row| live(row) && row.borrow().holds())
        {
            self.keep_watch();
            return Vec::new();
        }
        std::mem::take(&mut self.owed)
    }

    fn keep_watch(&mut self) {
        if !self.owed.is_empty() && !std::mem::replace(&mut self.watching, true) {
            (self.watch)();
        }
    }
}

/// Whether the monitor behind `row` still runs.
fn live(row: &watch::Receiver<Observed>) -> bool {
    row.has_changed().is_ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::lock_state::LockState;

    const CTRL: u32 = 0xe0;
    const LETTER: u32 = 0x04;

    fn up(code: u32) -> InputMsg {
        InputMsg::Key {
            code,
            down: false,
            mods: 0,
        }
    }
    fn down(code: u32) -> InputMsg {
        InputMsg::Key {
            code,
            down: true,
            mods: 0,
        }
    }
    fn free() -> Observed {
        Observed::user_desktop(LockState::Unlocked)
    }
    fn held() -> Observed {
        Observed::user_desktop(LockState::Locked)
    }
    fn counted() -> (HeldBack, Arc<AtomicUsize>) {
        let watches = Arc::new(AtomicUsize::new(0));
        let n = watches.clone();
        let hb = HeldBack::new(move || {
            n.fetch_add(1, Ordering::SeqCst);
        });
        (hb, watches)
    }
    fn msgs(due: Vec<(ObjectId, InputMsg)>) -> Vec<InputMsg> {
        due.into_iter().map(|(_, m)| m).collect()
    }

    /// The release waits for the session's reading, one watch runs meanwhile,
    /// and nothing is let go twice.
    #[test]
    fn what_is_owed_waits_for_the_end_of_the_hold() {
        let (mut hb, watches) = counted();
        let a = ObjectId::new();
        let (row, rx) = watch::channel(held());
        hb.row(a, rx);
        assert!(hb.on(a));
        hb.owe(a, [up(CTRL), up(LETTER)]);
        hb.owe(a, [up(CTRL)]);
        assert_eq!(watches.load(Ordering::SeqCst), 1, "one watch a hold");
        assert!(hb.due(a).is_empty(), "nothing during the hold");
        row.send(free()).unwrap();
        assert_eq!(msgs(hb.due(a)), [up(CTRL), up(LETTER)]);
        assert!(hb.due(a).is_empty());
        assert!(hb.over().is_empty(), "the watch's word comes to nothing");
    }

    /// The session that owes is gone, and its reading with it: only the watch
    /// says when. A session that starts meanwhile holds it back while its own
    /// reading does.
    #[test]
    fn a_closed_sessions_releases_wait_for_the_watch() {
        let (mut hb, watches) = counted();
        let (a, b) = (ObjectId::new(), ObjectId::new());
        let (row_a, rx) = watch::channel(held());
        hb.row(a, rx);
        // Its monitor ends just ahead of its close: its last reading stands
        // for its own releases.
        drop(row_a);
        assert!(hb.on(a));
        assert!(!hb.on(b), "and for nobody else's");
        hb.owe(a, [up(CTRL)]);
        hb.closed(a);
        assert!(hb.due(b).is_empty(), "no reading of its own yet");

        let (row_b, rx) = watch::channel(held());
        hb.row(b, rx);
        assert!(hb.over().is_empty(), "b still reads a hold");
        assert_eq!(watches.load(Ordering::SeqCst), 2, "so it is watched on");
        row_b.send(free()).unwrap();
        assert_eq!(msgs(hb.over()), [up(CTRL)]);
    }

    /// The poll sees a hold up to [`UNSEEN`] late: the modifiers let go in
    /// that time are owed, a letter and an older one are not, and neither is
    /// one that is down again.
    #[test]
    fn a_modifier_let_go_just_before_the_hold_was_seen_is_owed() {
        let (mut hb, _) = counted();
        let a = ObjectId::new();
        let (row, rx) = watch::channel(free());
        hb.row(a, rx);
        let seen = Instant::now() + Duration::from_secs(60);
        let before = |ms| seen - Duration::from_millis(ms);
        hb.injected(a, &[up(0xe1)], before(5_000));
        hb.injected(a, &[up(0xe2), up(LETTER)], before(400));
        hb.injected(a, &[up(CTRL)], before(300));
        hb.injected(a, &[down(CTRL)], before(200));
        hb.moved(a, seen);
        row.send(held()).unwrap();
        hb.moved(a, seen);
        row.send(free()).unwrap();
        assert_eq!(msgs(hb.due(a)), [up(0xe2)]);
    }

    /// Two viewers' readings may be a poll apart: a key one of them has
    /// pressed since is its own now, not owed.
    #[test]
    fn a_key_pressed_again_is_owed_no_release() {
        let (mut hb, _) = counted();
        let a = ObjectId::new();
        hb.owe(a, [up(CTRL), up(LETTER)]);
        hb.injected(a, &[down(CTRL)], Instant::now());
        assert_eq!(msgs(hb.over()), [up(LETTER)]);
    }
}
