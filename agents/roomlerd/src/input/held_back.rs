// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — what a controller lets go of where the host does not take it: under
//! its lock screen, a UAC prompt, or a window with more rights than this
//! worker. Every such release is owed, and comes when the host takes it again.
//!
//! **The lock screen and a UAC prompt.**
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
//! menu, and a stuck letter changes no other key. When the last session ends
//! in that time, no reading is left to show the hold: the watch for its end
//! says whether there was one ([`HeldBack::closed`]).
//!
//! Accepted: a right button PRESSED in that time goes nowhere, and its release,
//! owed, comes up alone on the person's desktop, where a window may open a
//! menu. Nothing here can know whether the press landed, and a button that
//! stays down is worse than a menu.
//!
//! Keep busy moves the pointer past this gate, behind one of its own: it does
//! nothing while the console is locked or input is on a secure desktop.
//!
//! **A window with more rights** (`super::front`). It refuses this worker's
//! input without a word, and nothing tells the worker that a release was lost.
//! ⚠️ So nothing is held back for it: every event is injected as ever, and a
//! window wrongly taken for such a one costs a controller no input. What is let
//! go is kept beside that ([`LetGo`]) until a look a moment later, since the
//! window may come up as the release goes in. Was such a window in front, before
//! the release or at a look, the key or button is asked for once the window in
//! front takes this worker's input. It is let go of again if ALL of this holds:
//!
//! - it still reads down, so a release that did land is never repeated;
//! - no session holds it: one that does lets go of it itself;
//! - no person at the machine can be holding it. The system keeps one state for
//!   their key and a controller's, so theirs would go up with it. A hand shows
//!   itself: a held key repeats ([`KEY_REPEATS`]), a hand on a button moves the
//!   mouse ([`HAND_MOVES`]).
//!
//! Accepted: a person's key counts as nobody's after a pause that long in which
//! it did not repeat (another key was pressed after it), and while a
//! controller's input hides theirs (`presence::MACHINE_SLACK_MS`). They lose it
//! once, as they do whenever a controller lets go of the same key. The repeat
//! is that key-up and nothing more: the Windows key's may open Start and Alt's
//! a window's menu bar, as the controller's own would have. And what is owed
//! ends with this process.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use tokio::sync::watch;

use super::InputMsg;
use super::arbiter::{Held, MODIFIER_CODES};
use super::front::Front;
use crate::lock_state::{Observed, POLL_INTERVAL};

/// How long before a hold was seen it may have begun: a poll, and the time its
/// read takes.
const UNSEEN: Duration = POLL_INTERVAL.saturating_mul(2);

/// How long after a release the window in front is looked at again, and from
/// one look to the next while something waits for that window to go.
pub(super) const LOOK_AFTER: Duration = Duration::from_millis(250);

/// How long a person must have touched nothing before a key that reads down is
/// nobody's: Windows repeats a key that is held after a second at most.
const KEY_REPEATS: Duration = Duration::from_millis(1_500);

/// The same for a button, which does not repeat.
const HAND_MOVES: Duration = Duration::from_secs(10);

/// A release that was injected, until it is known whether the host took it.
struct LetGo {
    by: ObjectId,
    held: Held,
    /// A window that refuses this worker's input was in front, before it was
    /// injected or at a look after it.
    refused: bool,
    /// The look that runs began after it.
    looked_at: bool,
}

/// How the window in front is looked at.
struct Looks {
    front: Arc<dyn Front>,
    /// Has [`HeldBack::looked`] called in a moment, whoever is gone by then.
    ask: Box<dyn FnMut() + Send>,
}

/// What was let go and did not reach the person's desktop, or may not have. The
/// arbiter's worker owns the one there is.
pub(super) struct HeldBack {
    /// Each session's reading of the host's lock (`lock_state::spawn_monitor`).
    rows: HashMap<ObjectId, watch::Receiver<Observed>>,
    /// Let go during a hold, in order, and by whom.
    owed: Vec<(ObjectId, InputMsg)>,
    /// The modifiers let go in the last [`UNSEEN`], by whom and when.
    lately: Vec<(Instant, ObjectId, u32)>,
    /// Those of them that no session's reading can judge any more
    /// ([`Self::closed`]): owed if the watch's first one shows a hold.
    in_doubt: Vec<(ObjectId, InputMsg)>,
    /// The sessions whose input a hold drops now, and that was said.
    dropping: HashSet<ObjectId>,
    /// `watch` runs and has not said [`Self::over`] yet.
    watching: bool,
    /// Watches for the end of the hold on its own, since the session that
    /// owes may be gone by then, and its reading with it.
    watch: Box<dyn FnMut() + Send>,
    /// Where a window can refuse this worker's input.
    looks: Option<Looks>,
    let_go: Vec<LetGo>,
    /// A look was asked for and has not come.
    looking: bool,
    /// That a window refuses input was said, for the releases it refused.
    said: bool,
}

impl HeldBack {
    pub(super) fn new(watch: impl FnMut() + Send + 'static) -> Self {
        Self {
            rows: HashMap::new(),
            owed: Vec::new(),
            lately: Vec::new(),
            in_doubt: Vec::new(),
            dropping: HashSet::new(),
            watching: false,
            watch: Box::new(watch),
            looks: None,
            let_go: Vec::new(),
            looking: false,
            said: false,
        }
    }

    /// The window in front may refuse this worker's input: `front` reads it,
    /// and `ask` has [`Self::looked`] called, once, [`LOOK_AFTER`] later.
    pub(super) fn looking_at(
        mut self,
        front: Arc<dyn Front>,
        ask: impl FnMut() + Send + 'static,
    ) -> Self {
        self.looks = Some(Looks {
            front,
            ask: Box::new(ask),
        });
        self
    }

    /// `session` reads the host's lock from `row`, whose first value may show
    /// a hold already.
    pub(super) fn row(&mut self, session: ObjectId, row: watch::Receiver<Observed>, now: Instant) {
        self.rows.insert(session, row);
        self.moved(session, now);
    }

    #[cfg(test)]
    pub(super) fn rows_len(&self) -> usize {
        self.rows.len()
    }

    /// `session` is gone. What it owes stays owed. With no reading left that
    /// can show a hold which had begun unseen, the modifiers let go lately are
    /// in doubt, and the watch says. They are not owed as they are: after a
    /// close with no hold the person at the machine may be holding that key.
    pub(super) fn closed(&mut self, session: ObjectId, now: Instant) {
        // Its reading may show a hold whose `moved` is still on its way.
        self.moved(session, now);
        self.rows.remove(&session);
        self.dropping.remove(&session);
        if !self.rows.values().any(tells) {
            let doubt = self.take_lately(now, |_| true);
            self.in_doubt.extend(doubt);
            self.keep_watch();
        }
    }

    /// Whether nothing of `session`'s may be injected now: its own reading
    /// holds it, or another session read that the host is held. A read that
    /// failed holds its own session alone (`Observed::host_holds`): one
    /// viewer's slow or broken probe is no reason to drop another's input. So
    /// does one whose monitor has ended, since it keeps its last value for
    /// ever; its session's close comes right after.
    pub(super) fn on(&self, session: ObjectId) -> bool {
        self.host_held() || self.own(session, Observed::holds)
    }

    /// Whether a session's reading says that the HOST is held.
    fn host_held(&self) -> bool {
        self.rows
            .values()
            .any(|row| live(row) && row.borrow().host_holds())
    }

    fn own(&self, session: ObjectId, says: fn(Observed) -> bool) -> bool {
        self.rows
            .get(&session)
            .is_some_and(|row| says(*row.borrow()))
    }

    /// An event of `session`'s is dropped by a hold: whose reading it is, for
    /// the one line a run of them gets. `None` behind the first, until its
    /// input goes in again ([`Self::due`]).
    pub(super) fn first_dropped(&mut self, session: ObjectId) -> Option<&'static str> {
        self.dropping.insert(session).then(|| {
            if self.own(session, Observed::holds) {
                "its own"
            } else {
                "another session's"
            }
        })
    }

    /// `releases`, let go by `session` during a hold.
    pub(super) fn owe(&mut self, session: ObjectId, releases: impl IntoIterator<Item = InputMsg>) {
        self.add(releases.into_iter().map(|release| (session, release)));
        self.keep_watch();
    }

    fn add(&mut self, releases: impl IntoIterator<Item = (ObjectId, InputMsg)>) {
        for (by, release) in releases {
            if !self.owed.iter().any(|(_, owed)| *owed == release) {
                self.owed.push((by, release));
            }
        }
    }

    /// The releases of the modifiers let go within [`UNSEEN`] by a session
    /// that is `of` them, which are then no longer lately.
    fn take_lately(
        &mut self,
        now: Instant,
        of: impl Fn(ObjectId) -> bool,
    ) -> Vec<(ObjectId, InputMsg)> {
        let (taken, left): (Vec<_>, Vec<_>) = std::mem::take(&mut self.lately)
            .into_iter()
            .filter(|(at, ..)| now.duration_since(*at) <= UNSEEN)
            .partition(|(_, by, _)| of(*by));
        self.lately = left;
        let release = |code| InputMsg::Key {
            code,
            down: false,
            mods: 0,
        };
        taken
            .into_iter()
            .map(|(_, by, code)| (by, release(code)))
            .collect()
    }

    /// Whether the window in front refuses a release among `msgs`, which are
    /// injected next. ⚠️ Asked ahead of that: it may be gone right behind it,
    /// and one that comes up right behind it is what the look is for. Nothing
    /// but a release is worth the read.
    pub(super) fn refused<'a>(&self, msgs: impl IntoIterator<Item = &'a InputMsg>) -> bool {
        self.looks.as_ref().is_some_and(|looks| {
            msgs.into_iter().any(|m| Held::let_go_by(m).is_some())
                && looks.front.refuses() == Some(true)
        })
    }

    /// `msgs` of `session` were injected, their releases `refused` or not:
    /// which modifiers were let go, and a key pressed again is no longer owed a
    /// release.
    pub(super) fn injected(
        &mut self,
        session: ObjectId,
        msgs: &[InputMsg],
        refused: bool,
        now: Instant,
    ) {
        for msg in msgs {
            self.keep(session, msg, refused);
            let InputMsg::Key { code, down, .. } = msg else {
                continue;
            };
            if *down {
                self.lately.retain(|(_, _, let_go)| let_go != code);
                for waits in [&mut self.owed, &mut self.in_doubt] {
                    waits.retain(
                        |(_, msg)| !matches!(msg, InputMsg::Key { code: c, .. } if c == code),
                    );
                }
            } else if MODIFIER_CODES.contains(code) {
                self.lately
                    .retain(|(at, _, let_go)| now.duration_since(*at) <= UNSEEN && let_go != code);
                self.lately.push((now, session, *code));
            }
        }
    }

    /// `session`'s reading moved. A hold that began owes the modifiers let go
    /// just before it was seen: everyone's, or, by a read that failed, its own.
    pub(super) fn moved(&mut self, session: ObjectId, now: Instant) {
        if !self.on(session) {
            return;
        }
        let everyones = self.host_held() || self.own(session, Observed::host_holds);
        let mut owed = self.take_lately(now, |by| everyones || by == session);
        if everyones {
            owed.append(&mut self.in_doubt);
        }
        self.add(owed);
        self.keep_watch();
    }

    /// What is owed and can be injected now, by `session`'s reading and every
    /// other that says something of the host.
    pub(super) fn due(&mut self, session: ObjectId) -> Vec<(ObjectId, InputMsg)> {
        if self.on(session) {
            return Vec::new();
        }
        self.dropping.remove(&session);
        if !self.rows.contains_key(&session) {
            return Vec::new();
        }
        std::mem::take(&mut self.owed)
    }

    /// The watch read that the hold is over: what is owed, unless a session's
    /// reading holds again (or still: it may be a poll older than the
    /// watch's). Then the watch goes on. `held`: its first reading showed a
    /// hold (or failed), so what was in doubt was let go onto that, and is owed
    /// as well. Otherwise it was let go where it belongs, and is done.
    pub(super) fn over(&mut self, held: bool) -> Vec<(ObjectId, InputMsg)> {
        self.watching = false;
        let in_doubt = std::mem::take(&mut self.in_doubt);
        if held {
            self.add(in_doubt);
        }
        if self.host_held() {
            self.keep_watch();
            return Vec::new();
        }
        std::mem::take(&mut self.owed)
    }

    /// `msg` was injected: what it lets go of is kept until a look says that
    /// the host took it, and what it presses is somebody's again.
    fn keep(&mut self, by: ObjectId, msg: &InputMsg, refused: bool) {
        if self.looks.is_none() {
            return;
        }
        let let_go = Held::let_go_by(msg);
        if let Some(held) = let_go.or(Held::pressed_by(msg)) {
            self.let_go.retain(|l| l.held != held);
        }
        if let Some(held) = let_go {
            self.let_go.push(LetGo {
                by,
                held,
                refused,
                looked_at: false,
            });
            self.say_refused();
            self.look();
        }
    }

    /// The look a release asked for has come. What it covers and no window
    /// refused is done with; the rest is [`Self::not_taken`]'s, and looked at
    /// again while any is left.
    pub(super) fn looked(&mut self, holds: impl Fn(Held) -> bool) -> Vec<(ObjectId, InputMsg)> {
        self.looking = false;
        let refuses = self.looks.as_ref().and_then(|looks| looks.front.refuses());
        if refuses == Some(true) {
            for l in &mut self.let_go {
                l.refused = true;
            }
            self.say_refused();
        }
        self.let_go.retain(|l| l.refused || !l.looked_at);
        let due = self.not_taken(holds);
        self.look();
        due
    }

    /// Of what a window refused, what is to be let go of again, now that the
    /// window in front takes this worker's input (the module's comment has the
    /// three conditions). Nothing while such a window is still there, or the
    /// host is held.
    pub(super) fn not_taken(&mut self, holds: impl Fn(Held) -> bool) -> Vec<(ObjectId, InputMsg)> {
        if !self.let_go.iter().any(|l| l.refused) || self.host_held() {
            return Vec::new();
        }
        let Some(Looks { front, .. }) = &self.looks else {
            return Vec::new();
        };
        if front.refuses() != Some(false) {
            return Vec::new();
        }
        let idle = front.person_idle();
        let mut due = Vec::new();
        self.let_go.retain(|l| {
            if !l.refused {
                return true;
            }
            if holds(l.held) {
                return false;
            }
            let shows = match l.held {
                Held::Key(_) => KEY_REPEATS,
                Held::Btn(_) => HAND_MOVES,
            };
            if idle.is_none_or(|idle| idle < shows) {
                return true;
            }
            if front.down(l.held) {
                due.push((l.by, l.held.release_msg()));
            }
            false
        });
        self.said &= self.let_go.iter().any(|l| l.refused);
        due
    }

    /// One line for the releases that wait for one window, without a word of
    /// which they are.
    fn say_refused(&mut self) {
        if self.let_go.iter().any(|l| l.refused) && !std::mem::replace(&mut self.said, true) {
            tracing::info!(
                "input arbiter: the window in front has more rights than this daemon, and the \
                 system refuses its input — what is let go there is looked at again once the \
                 window is gone (#3316)"
            );
        }
    }

    fn look(&mut self) {
        if self.let_go.is_empty() || self.looking {
            return;
        }
        if let Some(looks) = &mut self.looks {
            self.looking = true;
            for l in &mut self.let_go {
                l.looked_at = true;
            }
            (looks.ask)();
        }
    }

    fn keep_watch(&mut self) {
        let waits = !self.owed.is_empty() || !self.in_doubt.is_empty();
        if waits && !std::mem::replace(&mut self.watching, true) {
            (self.watch)();
        }
    }
}

/// Whether `row` would show a hold of the host: its monitor runs, and its last
/// read did not fail.
fn tells(row: &watch::Receiver<Observed>) -> bool {
    let seen = *row.borrow();
    live(row) && seen.holds() == seen.host_holds()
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
        hb.row(a, rx, Instant::now());
        assert!(hb.on(a));
        hb.owe(a, [up(CTRL), up(LETTER)]);
        hb.owe(a, [up(CTRL)]);
        assert_eq!(watches.load(Ordering::SeqCst), 1, "one watch a hold");
        assert!(hb.due(a).is_empty(), "nothing during the hold");
        row.send(free()).unwrap();
        assert_eq!(msgs(hb.due(a)), [up(CTRL), up(LETTER)]);
        assert!(hb.due(a).is_empty());
        assert!(
            hb.over(true).is_empty(),
            "the watch's word comes to nothing"
        );
    }

    /// The session that owes is gone, and its reading with it: only the watch
    /// says when. A session that starts meanwhile holds it back while its own
    /// reading does.
    #[test]
    fn a_closed_sessions_releases_wait_for_the_watch() {
        let (mut hb, watches) = counted();
        let (a, b) = (ObjectId::new(), ObjectId::new());
        let (row_a, rx) = watch::channel(held());
        hb.row(a, rx, Instant::now());
        // Its monitor ends just ahead of its close: its last reading stands
        // for its own releases.
        drop(row_a);
        assert!(hb.on(a));
        assert!(!hb.on(b), "and for nobody else's");
        hb.owe(a, [up(CTRL)]);
        hb.closed(a, Instant::now());
        assert!(hb.due(b).is_empty(), "no reading of its own yet");

        let (row_b, rx) = watch::channel(held());
        hb.row(b, rx, Instant::now());
        assert!(hb.over(true).is_empty(), "b still reads a hold");
        assert_eq!(watches.load(Ordering::SeqCst), 2, "so it is watched on");
        row_b.send(free()).unwrap();
        assert_eq!(msgs(hb.over(true)), [up(CTRL)]);
    }

    /// The poll sees a hold up to [`UNSEEN`] late: the modifiers let go in
    /// that time are owed, a letter and an older one are not, and neither is
    /// one that is down again.
    #[test]
    fn a_modifier_let_go_just_before_the_hold_was_seen_is_owed() {
        let (mut hb, _) = counted();
        let a = ObjectId::new();
        let (row, rx) = watch::channel(free());
        hb.row(a, rx, Instant::now());
        let seen = Instant::now() + Duration::from_secs(60);
        let before = |ms| seen - Duration::from_millis(ms);
        hb.injected(a, &[up(0xe1)], false, before(5_000));
        hb.injected(a, &[up(0xe2), up(LETTER)], false, before(400));
        hb.injected(a, &[up(CTRL)], false, before(300));
        hb.injected(a, &[down(CTRL)], false, before(200));
        hb.moved(a, seen);
        row.send(held()).unwrap();
        hb.moved(a, seen);
        row.send(free()).unwrap();
        assert_eq!(msgs(hb.due(a)), [up(0xe2)]);
    }

    /// A read that failed is no reading of the host: it holds the session whose
    /// it was, and owes what that one let go lately, not what another did. A
    /// hold somebody read owes everyone's.
    #[test]
    fn a_failed_read_is_its_own_sessions_alone() {
        let (mut hb, _) = counted();
        let (a, b, now) = (ObjectId::new(), ObjectId::new(), Instant::now());
        let (row_a, rx) = watch::channel(free());
        hb.row(a, rx, now);
        let (_row_b, rx) = watch::channel(free());
        hb.row(b, rx, now);
        hb.injected(a, &[up(0xe1)], false, now);
        hb.injected(b, &[up(CTRL)], false, now);

        row_a.send(Observed::failed_probe()).unwrap();
        hb.moved(a, now);
        assert!(hb.on(a) && !hb.on(b));
        assert_eq!(msgs(hb.due(b)), [up(0xe1)]);
        row_a.send(held()).unwrap();
        hb.moved(a, now);
        assert!(hb.on(b));
        assert!(hb.due(b).is_empty());
        row_a.send(Observed::failed_probe()).unwrap();
        assert_eq!(msgs(hb.over(true)), [up(CTRL)]);
    }

    /// The last session ends just after it let go of two modifiers. No reading
    /// is left to show a hold, so the watch says whether there was one. A key
    /// that somebody presses meanwhile is theirs.
    #[test]
    fn what_the_last_session_let_go_waits_for_the_watchs_word() {
        for (was_held, owed) in [(true, vec![up(CTRL)]), (false, vec![])] {
            let (mut hb, watches) = counted();
            let (a, b, now) = (ObjectId::new(), ObjectId::new(), Instant::now());
            let (row_a, rx) = watch::channel(free());
            hb.row(a, rx, now);
            hb.injected(a, &[up(CTRL), up(0xe1)], false, now);
            drop(row_a);
            hb.closed(a, now);
            assert_eq!(watches.load(Ordering::SeqCst), 1);
            hb.injected(b, &[down(0xe1)], false, now);
            assert_eq!(msgs(hb.over(was_held)), owed);
            assert!(hb.over(true).is_empty(), "settled once");
        }
    }

    /// The last session read the hold, and ended before anybody was told: that
    /// is no doubt, whatever the watch reads later.
    #[test]
    fn a_hold_the_last_session_read_is_owed_for() {
        let (mut hb, _) = counted();
        let (a, now) = (ObjectId::new(), Instant::now());
        let (row, rx) = watch::channel(free());
        hb.row(a, rx, now);
        hb.injected(a, &[up(CTRL)], false, now);
        row.send(held()).unwrap();
        drop(row);
        hb.closed(a, now);
        assert_eq!(msgs(hb.over(false)), [up(CTRL)]);
    }

    /// Another session's reading is left, so it shows the hold, and nothing is
    /// in doubt. One whose read failed shows nothing.
    #[test]
    fn a_reading_that_is_left_needs_no_watch() {
        for (left, watched) in [(free(), 0), (Observed::failed_probe(), 1)] {
            let (mut hb, watches) = counted();
            let (a, b, now) = (ObjectId::new(), ObjectId::new(), Instant::now());
            let (_row_a, rx) = watch::channel(free());
            hb.row(a, rx, now);
            let (row_b, rx) = watch::channel(left);
            hb.row(b, rx, now);
            hb.injected(a, &[up(CTRL)], false, now);
            hb.closed(a, now);
            assert_eq!(watches.load(Ordering::SeqCst), watched, "{left:?}");
            row_b.send(held()).unwrap();
            hb.moved(b, now);
            row_b.send(free()).unwrap();
            assert_eq!(msgs(hb.due(b)), [up(CTRL)], "{left:?}");
        }
    }

    /// A session that joins during the hold reads it from its start, and its
    /// own reading may show the end ahead of the watch: what was in doubt is
    /// ahead of its first event all the same.
    #[test]
    fn a_session_that_joins_a_hold_settles_the_doubt() {
        let (mut hb, _) = counted();
        let (a, c, now) = (ObjectId::new(), ObjectId::new(), Instant::now());
        hb.injected(a, &[up(CTRL)], false, now);
        hb.closed(a, now);
        let (row_c, rx) = watch::channel(held());
        hb.row(c, rx, now + UNSEEN * 5);
        row_c.send(free()).unwrap();
        assert_eq!(msgs(hb.due(c)), [up(CTRL)]);
        assert!(hb.over(true).is_empty());
    }

    /// Two viewers' readings may be a poll apart: a key one of them has
    /// pressed since is its own now, not owed.
    #[test]
    fn a_key_pressed_again_is_owed_no_release() {
        let (mut hb, _) = counted();
        let a = ObjectId::new();
        hb.owe(a, [up(CTRL), up(LETTER)]);
        hb.injected(a, &[down(CTRL)], false, Instant::now());
        assert_eq!(msgs(hb.over(true)), [up(LETTER)]);
    }
}
