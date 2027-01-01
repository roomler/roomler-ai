// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4853 (FR-164) — which end locks, and when: at once after an end, up to
//! [`GRACE`] later after a DROP.
//!
//! A dropped session (its peer, its socket or its picture was lost) is often
//! back within seconds. Locked at once, its controller comes back to a lock
//! screen, and `auto` finds the screen locked at a start it did not lock. So
//! when the LAST live session was dropped and a lock is owed, the lock waits:
//!
//! * a CONNECTED session of the same controller ([`Controller`]) within
//!   [`GRACE`] cancels the wait. The lock stays owed, and that session's end
//!   decides again. A session that only began cancels nothing: a page that
//!   redials on a network that never connects would keep the screen open.
//! * another controller's start makes the lock fall first, before that
//!   session's answer leaves (`read_start`).
//! * nobody back: the computer is locked when the time is up.
//! * a stop, a sleep, a hard exit and the switch turned off take the lock at
//!   once, and a drop that comes after them locks at once.
//!
//! However it is taken, a lock that waited is for the session the controller
//! left ([`Target`]): on Linux the screen may show another one by then.
//!
//! The time runs from the moment this device knew of the loss
//! ([`End::Dropped`]): a session FR-138 kept through its socket's loss has
//! had that time already. It is an [`Instant`], so setting the clock changes
//! nothing. Every wait ends in a lock or in a live session of the same
//! controller. A process that crashes or is killed inside one takes no lock,
//! as one that dies while a session is live never did. One such kill is the
//! Windows service's own, with the same person's screen still on: where its
//! worker runs a person's own enrollment and the machine gets one, that worker
//! is ended outright for a SYSTEM one (`win_service/supervisor.rs`,
//! `decide_spawn`'s swap up). Accepted: its stop event, which would take the
//! lock, would also take an ephemeral enrollment out of its organization.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::{EndReason, LockOnEnd};
use roomler_ai_remote_control::signaling::{
    LIMIT_HOLD_EXPIRED, LIMIT_NO_PATH, LIMIT_NO_PATH_MESH_OFF, LIMIT_REDIAL,
};
use tracing::{info, warn};

use super::{Found, wants_lock};

/// How long the lock waits for a dropped session's controller, from the
/// moment this device knew of the loss.
pub const GRACE: Duration = Duration::from_secs(20);

/// Who controls a session, as a grace compares them: the person's account,
/// and the org whose connection their request came over (`None` for the
/// primary). The same person from another org is another controller. An
/// outside viewer (FR-52) is nobody here, so their drop locks at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Controller {
    pub org: Option<String>,
    pub user: ObjectId,
}

/// How a session ended, as far as the lock cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Its peer, its socket or its picture was lost, and this device has
    /// known it since then.
    Dropped(Instant),
    /// Any other end: a Disconnect on either side, an admin's end, a limit,
    /// a stop. The last one locks at once.
    AtOnce,
}

/// What this device's own table says of a session when the server's
/// `rc:terminate` for it arrives, read before the table lets it go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Held {
    /// Its peer reads connected.
    pub connected: bool,
    /// FR-138 kept it through the loss of its socket, since then.
    pub kept_since: Option<Instant>,
}

/// How a session ended, from the server's `rc:terminate`. A drop only where
/// something says so; every other word, and one this build does not know, is
/// an end like any other.
///
/// | the server says | and | it is |
/// |---|---|---|
/// | `controller_hangup` | `redial`: the page gave up a session it lost, or its socket went | a drop |
/// | `controller_hangup` | `hold_expired`: held for a viewer that never came back (FR-138) | a drop |
/// | `error` | this device's own peer is not connected: the echo of its own report that it failed, or found no path | a drop |
/// | `agent_disconnect` | this device kept the session through its socket's loss | a drop |
/// | anything else | | an end |
///
/// A session kept through its socket's loss was dropped when the socket went,
/// any other one now.
pub fn by_server(reason: EndReason, limit: Option<&str>, held: Held, now: Instant) -> End {
    let lost = match reason {
        EndReason::ControllerHangup => {
            matches!(limit, Some(LIMIT_REDIAL | LIMIT_HOLD_EXPIRED))
        }
        EndReason::Error => {
            !held.connected && matches!(limit, None | Some(LIMIT_NO_PATH | LIMIT_NO_PATH_MESH_OFF))
        }
        EndReason::AgentDisconnect => held.kept_since.is_some(),
        _ => false,
    };
    if lost {
        End::Dropped(held.kept_since.unwrap_or(now))
    } else {
        End::AtOnce
    }
}

/// What a session begins with, as the lock keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Began {
    pub who: Option<Controller>,
    pub policy: LockOnEnd,
    pub found: Found,
    /// Its start was read while a grace ran for this same controller: the
    /// screen it found is the one the grace left open.
    pub in_grace: bool,
}

/// Which session a lock is for, as logind names it. A lock that waited is for
/// the one its wait read as it began: the one the controller left. `None`, for
/// a lock that did not wait, where nothing could be read, and on Windows, whose
/// lock is this process's own session's, is the one the screen shows when the
/// call is made.
pub type Target = Option<String>;

/// What the caller does now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// Lock the computer.
    Lock(Target),
    /// Wait until `until`, then ask [`Tracker::due`] with this `turn`.
    Wait {
        until: Instant,
        turn: u64,
    },
}

/// Whether a wait is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Due {
    /// Somebody else ended it: the controller is back, or the lock was taken.
    Gone,
    /// This long yet.
    In(Duration),
    /// The time is up: lock the computer.
    Now(Target),
}

/// Whose grace runs, to a session about to begin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Meets {
    /// None runs.
    None,
    /// This same controller's.
    Own,
    /// Another's: the lock is taken out, and the caller locks first.
    Other(Target),
}

struct Live {
    wants: bool,
    who: Option<Controller>,
    /// Its peer has been connected: there was a controller to lose.
    connected: bool,
}

/// A lock that waits for `who`, until `until`, and what it will lock.
struct Grace {
    who: Controller,
    until: Instant,
    turn: u64,
    left: Target,
}

/// The live sessions and their decisions, whether a lock is owed since the
/// last one was taken, and the grace it may wait in. The decisions live here,
/// not on the screen, so they are tested without locking anything. It reads no
/// clock: the time comes in.
///
/// One grace at a time, and only with a lock owed. It waits for the controller
/// of the LAST session to end: when two were dropped together, the other one's
/// return is another controller's.
pub struct Tracker {
    live: HashMap<ObjectId, Live>,
    pending: bool,
    length: Duration,
    grace: Option<Grace>,
    turns: u64,
    on: bool,
    stopping: bool,
    asleep: bool,
}

impl Tracker {
    pub fn new(length: Duration) -> Self {
        Self {
            live: HashMap::new(),
            pending: false,
            length,
            grace: None,
            turns: 0,
            on: true,
            stopping: false,
            asleep: false,
        }
    }

    /// A session went live. A second start for the same session (a re-offer
    /// builds a new peer under the same id) keeps the FIRST decision: what
    /// `auto` found then is what it must restore, not what the session has
    /// made of the screen since.
    ///
    /// One begun while a grace runs, or whose start was read in it, found the
    /// screen the grace left open: it locks at its own end, unless its policy
    /// is `never`. Where that grace is another controller's, the lock falls
    /// here ([`Self::meets`] came first, unless the drop came between).
    pub fn started(&mut self, session: ObjectId, began: Began) -> Step {
        if self.live.contains_key(&session) {
            return Step::Nothing;
        }
        let Began {
            who,
            policy,
            found,
            in_grace,
        } = began;
        let in_grace = in_grace || self.grace.is_some();
        let meets = self.meets(who.as_ref());
        self.live.insert(
            session,
            Live {
                wants: wants_lock(policy, found) || (in_grace && policy != LockOnEnd::Never),
                who,
                connected: false,
            },
        );
        match meets {
            Meets::Other(left) => Step::Lock(left),
            Meets::None | Meets::Own => Step::Nothing,
        }
    }

    /// The session's peer connected. `true` when that is the return a grace
    /// waited for: the lock waits no more, and is still owed.
    pub fn connected(&mut self, session: &ObjectId, now: Instant) -> bool {
        let Some(live) = self.live.get_mut(session) else {
            return false;
        };
        live.connected = true;
        let who = live.who.as_ref();
        self.grace
            .take_if(|g| Some(&g.who) == who && now < g.until)
            .is_some()
    }

    /// #5512 — a live session's peer has been connected: somebody views or
    /// controls this computer. One that only began has no viewer yet.
    pub fn in_session(&self) -> bool {
        self.live.values().any(|live| live.connected)
    }

    /// A session ended. An end for a session never started here changes
    /// nothing. The last live session's end locks, waits, or changes nothing;
    /// an earlier one's leaves what it owes to the last.
    pub fn ended(&mut self, session: &ObjectId, how: End, now: Instant) -> Step {
        let Some(was) = self.live.remove(session) else {
            return Step::Nothing;
        };
        self.pending |= was.wants;
        if !self.live.is_empty() || !self.pending {
            return Step::Nothing;
        }
        if let (End::Dropped(since), Some(who)) = (how, was.who)
            && self.may_wait()
        {
            // The same controller's redial that never connected: the first
            // loss's time runs on.
            if self.grace.as_ref().is_some_and(|g| g.who == who) && !was.connected {
                return Step::Nothing;
            }
            let until = since + self.length;
            if was.connected && now < until {
                self.turns += 1;
                let turn = self.turns;
                self.grace = Some(Grace {
                    who,
                    until,
                    turn,
                    left: None,
                });
                return Step::Wait { until, turn };
            }
        }
        Step::Lock(self.take())
    }

    /// The wait numbered `turn` has read which session it will lock.
    pub fn left(&mut self, turn: u64, session: Target) {
        if let Some(g) = self.grace.as_mut().filter(|g| g.turn == turn) {
            g.left = session;
        }
    }

    /// A session whose answer never left. One that never went live leaves
    /// without a say, and a lock an earlier end owed is then taken, or waits
    /// on, with nobody live. One whose peer HAD connected (a re-offer's answer
    /// failed) stays, for its end to decide.
    pub fn forget(&mut self, session: &ObjectId) -> Step {
        if self.live.get(session).is_some_and(|l| l.connected) {
            return Step::Nothing;
        }
        let left = self.live.remove(session).is_some();
        if left && self.live.is_empty() && self.pending && self.grace.is_none() {
            return Step::Lock(self.take());
        }
        Step::Nothing
    }

    /// `who` is about to begin a session. Another controller's grace ends
    /// here, and the caller locks.
    pub fn meets(&mut self, who: Option<&Controller>) -> Meets {
        match &self.grace {
            None => Meets::None,
            Some(g) if Some(&g.who) == who => Meets::Own,
            Some(_) => Meets::Other(self.take()),
        }
    }

    /// The wait numbered `turn`, at `now`.
    pub fn due(&mut self, turn: u64, now: Instant) -> Due {
        match &self.grace {
            Some(g) if g.turn == turn => {
                let left = g.until.saturating_duration_since(now);
                if left > Duration::ZERO {
                    return Due::In(left);
                }
                Due::Now(self.take())
            }
            _ => Due::Gone,
        }
    }

    /// Take the lock a grace holds back, whoever it waits for: what to lock,
    /// where one waited.
    pub fn settle(&mut self) -> Option<Target> {
        self.grace.is_some().then(|| self.take())
    }

    /// The switch `lock_on_end_grace`. Off takes a lock that waits.
    pub fn set_on(&mut self, on: bool) -> Option<Target> {
        self.on = on;
        if on { None } else { self.settle() }
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    /// The process is stopping: a lock that waits is taken, and no drop waits
    /// any more.
    pub fn stop(&mut self) -> Option<Target> {
        self.stopping = true;
        self.settle()
    }

    /// The computer goes to sleep (`true`), as [`Self::stop`] until it woke.
    pub fn sleep(&mut self, asleep: bool) -> Option<Target> {
        self.asleep = asleep;
        if asleep { self.settle() } else { None }
    }

    fn may_wait(&self) -> bool {
        self.on && !self.stopping && !self.asleep
    }

    /// The lock is taken: nothing is owed, and nothing waits. What to lock.
    fn take(&mut self) -> Target {
        self.pending = false;
        self.grace.take().and_then(|g| g.left)
    }
}

/// Which session the screen shows now, where this platform names one.
pub(super) type Shown = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// What a call that locks came to, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fell {
    /// The computer is locked, or will be in a moment.
    Locked,
    /// The session the lock was for has signed out, so nothing is left to
    /// lock: whatever the screen shows is somebody else's. Only Linux names a
    /// session, so only Linux says this.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    SignedOut,
}

/// The call that locks a session, or, given none, the one the screen shows
/// then. A cell hands in one that locks nothing.
pub(super) type LockCall = Arc<dyn Fn(Option<&str>) -> Result<Fell, String> + Send + Sync>;

/// The [`Tracker`], the call that locks, and the wait between them.
pub(super) struct Keeper {
    tracker: Mutex<Tracker>,
    /// A wait ended early.
    changed: Condvar,
    shown: Shown,
    lock: LockCall,
}

/// A lock on its way, for a caller that must not outrun it.
#[must_use = "a process that ends, or a computer that sleeps, waits for the lock first"]
pub struct Settling(Option<mpsc::Receiver<()>>);

impl Settling {
    /// Wait for the lock, `bound` at most. `false` when it was still on its
    /// way; it goes on by itself.
    pub fn wait(self, bound: Duration) -> bool {
        self.0.is_none_or(|done| done.recv_timeout(bound).is_ok())
    }
}

impl Keeper {
    pub(super) fn new(grace: Duration, shown: Shown, lock: LockCall) -> Arc<Self> {
        Arc::new(Self {
            tracker: Mutex::new(Tracker::new(grace)),
            changed: Condvar::new(),
            shown,
            lock,
        })
    }

    fn tracker(&self) -> MutexGuard<'_, Tracker> {
        self.tracker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn started(self: &Arc<Self>, session: ObjectId, began: Began) {
        let step = self.tracker().started(session, began);
        self.act(step, session, "another_controller");
    }

    pub(super) fn connected(&self, session: ObjectId) {
        if self.tracker().connected(&session, Instant::now()) {
            self.changed.notify_all();
            info!(%session, "lock_on_end: the controller of the dropped session is back; the lock waits for this session's end");
        }
    }

    pub(super) fn in_session(&self) -> bool {
        self.tracker().in_session()
    }

    pub(super) fn ended(self: &Arc<Self>, session: ObjectId, how: End) {
        let step = self.tracker().ended(&session, how, Instant::now());
        self.act(step, session, "ended");
    }

    pub(super) fn forget(self: &Arc<Self>, session: ObjectId) {
        let step = self.tracker().forget(&session);
        self.act(step, session, "ended");
    }

    pub(super) fn meets(&self, who: Option<&Controller>) -> Meets {
        let meets = self.tracker().meets(who);
        if matches!(meets, Meets::Other(_)) {
            self.changed.notify_all();
        }
        meets
    }

    /// Whether the wait that runs has read what it will lock. For the cells.
    #[cfg(test)]
    fn knows_what_was_left(&self) -> bool {
        self.tracker()
            .grace
            .as_ref()
            .is_none_or(|g| g.left.is_some())
    }

    /// Take a lock that waits, on a thread of its own, for a caller about to
    /// leave (`why`).
    pub(super) fn settle(self: &Arc<Self>, why: &'static str) -> Settling {
        let owed = self.tracker().settle();
        self.settling(owed, why)
    }

    pub(super) fn set_on(self: &Arc<Self>, on: bool) {
        let owed = self.tracker().set_on(on);
        drop(self.settling(owed, "switch_off"));
    }

    pub(super) fn is_on(&self) -> bool {
        self.tracker().is_on()
    }

    pub(super) fn stop(self: &Arc<Self>) -> Settling {
        let owed = self.tracker().stop();
        self.settling(owed, "stopping")
    }

    pub(super) fn sleep(self: &Arc<Self>, asleep: bool) -> Settling {
        let owed = self.tracker().sleep(asleep);
        self.settling(owed, "sleep")
    }

    fn settling(self: &Arc<Self>, owed: Option<Target>, why: &'static str) -> Settling {
        let Some(left) = owed else {
            return Settling(None);
        };
        self.changed.notify_all();
        let (tx, rx) = mpsc::channel();
        self.on_a_thread(left, move |keeper, left| {
            keeper.take(left, None, why);
            let _ = tx.send(());
        });
        Settling(Some(rx))
    }

    fn act(self: &Arc<Self>, step: Step, session: ObjectId, why: &'static str) {
        match step {
            Step::Nothing => {}
            Step::Lock(left) => {
                self.changed.notify_all();
                self.on_a_thread(left, move |keeper, left| {
                    keeper.take(left, Some(session), why);
                });
            }
            Step::Wait { until, turn } => {
                let left = until.saturating_duration_since(Instant::now());
                info!(%session, wait_ms = left.as_millis() as u64,
                    "lock_on_end: the last session was dropped; the lock waits for its controller to come back");
                self.on_a_thread(None, move |keeper, _| {
                    // Read here and not at the call: `loginctl` may take a
                    // moment, and the signalling loop calls.
                    let left = (keeper.shown)();
                    keeper.tracker().left(turn, left);
                    if let Some(left) = keeper.wait(turn) {
                        keeper.take(left, Some(session), "nobody_back");
                    }
                });
            }
        }
    }

    /// Wait for the end of the wait numbered `turn`. When its time is up and
    /// nobody ended it, the lock is this thread's to take: what to lock.
    fn wait(&self, turn: u64) -> Option<Target> {
        let mut tracker = self.tracker();
        loop {
            match tracker.due(turn, Instant::now()) {
                Due::Gone => return None,
                Due::Now(left) => return Some(left),
                Due::In(left) => {
                    tracker = self
                        .changed
                        .wait_timeout(tracker, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        }
    }

    /// Run `f`, which ends in the lock on `left` or in the return it waited
    /// for, on a thread of its own: the OS call may take a moment, and a
    /// session's teardown must not wait on it. Where no thread starts, the lock
    /// is taken here, now: slow for the caller, and never lost.
    fn on_a_thread(
        self: &Arc<Self>,
        left: Target,
        f: impl FnOnce(&Arc<Self>, Target) + Send + 'static,
    ) {
        let keeper = Arc::clone(self);
        let to_lock = left.clone();
        let started = std::thread::Builder::new()
            .name("lock-on-end".into())
            .spawn(move || f(&keeper, to_lock));
        if let Err(e) = started {
            warn!(error = %e, "lock_on_end: no thread to lock the computer on; locking here");
            let _ = self.tracker().settle();
            self.take(left, None, "no_thread");
        }
    }

    /// Lock the computer (`left`: which session), and say so, with why now.
    /// `None` when it could not be locked.
    pub(super) fn take(
        &self,
        left: Target,
        session: Option<ObjectId>,
        why: &'static str,
    ) -> Option<Fell> {
        let session = session.map_or_else(|| "-".into(), |s| s.to_hex());
        let fell = (self.lock)(left.as_deref());
        let left = left.as_deref().unwrap_or("-");
        match fell {
            Ok(Fell::Locked) => {
                info!(%session, why, left, "lock_on_end: the last session ended; the computer is locked");
                Some(Fell::Locked)
            }
            Ok(Fell::SignedOut) => {
                info!(%session, why, left, "lock_on_end: the session the dropped one left has signed out; no other session is locked");
                Some(Fell::SignedOut)
            }
            Err(e) => {
                warn!(%session, why, left, error = %e, "lock_on_end: the last session ended, but the computer could not be locked");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::start_after;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LOCKED: Found = Found {
        locked: true,
        unattended: false,
    };
    const HERE: Found = Found {
        locked: false,
        unattended: false,
    };

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn somebody() -> Controller {
        Controller {
            org: None,
            user: ObjectId::new(),
        }
    }

    /// A [`Tracker`] under a clock that moves only when a cell moves it.
    struct Rig {
        t: Tracker,
        now: Instant,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                t: Tracker::new(GRACE),
                // Far enough in, so that a cell can name a moment before it.
                now: Instant::now() + secs(3600),
            }
        }

        fn later(&mut self, by: Duration) -> &mut Self {
            self.now += by;
            self
        }

        /// `who`'s session began, its peer not connected yet.
        fn begins(
            &mut self,
            who: Option<&Controller>,
            policy: LockOnEnd,
            found: Found,
        ) -> ObjectId {
            let s = ObjectId::new();
            let in_grace = self.t.meets(who) == Meets::Own;
            let began = Began {
                who: who.cloned(),
                policy,
                found,
                in_grace,
            };
            assert_eq!(self.t.started(s, began), Step::Nothing);
            s
        }

        /// `who`'s session, under `always`, its peer connected.
        fn live(&mut self, who: &Controller) -> ObjectId {
            let s = self.begins(Some(who), LockOnEnd::Always, HERE);
            self.t.connected(&s, self.now);
            s
        }

        fn ends(&mut self, s: ObjectId) -> Step {
            self.t.ended(&s, End::AtOnce, self.now)
        }

        fn drops(&mut self, s: ObjectId) -> Step {
            self.t.ended(&s, End::Dropped(self.now), self.now)
        }

        /// The session was dropped, and the lock waits: for how long, and the
        /// wait's number.
        #[track_caller]
        fn waits(&mut self, s: ObjectId) -> (Duration, u64) {
            match self.drops(s) {
                Step::Wait { until, turn } => (until - self.now, turn),
                step => panic!("the lock did not wait after a drop: {step:?}"),
            }
        }
    }

    // ── As before #4853 ─────────────────────────────────────────────────────

    #[test]
    fn one_session_locks_at_its_end_only_when_it_asked() {
        let mut r = Rig::new();
        let a = r.begins(None, LockOnEnd::Auto, HERE);
        assert_eq!(
            r.ends(a),
            Step::Nothing,
            "found unlocked with someone there: left as it was"
        );
        let b = r.begins(None, LockOnEnd::Auto, LOCKED);
        assert_eq!(r.ends(b), Step::Lock(None), "found locked: locked again");
    }

    /// A session that ends while another is live waits: the lock comes at the
    /// last end, and only once.
    #[test]
    fn the_lock_waits_for_the_last_session() {
        let mut r = Rig::new();
        let a = r.begins(None, LockOnEnd::Always, HERE);
        let b = r.begins(None, LockOnEnd::Never, HERE);
        assert_eq!(r.ends(a), Step::Nothing, "b is still live");
        assert_eq!(
            r.ends(b),
            Step::Lock(None),
            "the last end locks, for a's sake"
        );
        let c = r.begins(None, LockOnEnd::Never, HERE);
        assert_eq!(
            r.ends(c),
            Step::Nothing,
            "the lock was taken; nothing is owed any more"
        );
    }

    /// A re-offer starts the same session again: the first decision stands.
    #[test]
    fn a_re_offer_keeps_the_first_decision() {
        let mut r = Rig::new();
        let a = r.begins(None, LockOnEnd::Auto, LOCKED);
        // The controller unlocked the screen, then the viewer re-offered.
        let again = Began {
            who: None,
            policy: LockOnEnd::Auto,
            found: HERE,
            in_grace: false,
        };
        assert_eq!(r.t.started(a, again), Step::Nothing);
        assert_eq!(
            r.ends(a),
            Step::Lock(None),
            "found locked at the start: locked again"
        );
    }

    #[test]
    fn an_unknown_end_or_an_aborted_session_never_locks() {
        let mut r = Rig::new();
        assert_eq!(r.ends(ObjectId::new()), Step::Nothing);
        let a = r.begins(None, LockOnEnd::Always, HERE);
        assert_eq!(r.t.forget(&a), Step::Nothing);
        assert_eq!(
            r.ends(a),
            Step::Nothing,
            "a session that never went live has no say"
        );
        let b = r.begins(None, LockOnEnd::Never, HERE);
        assert_eq!(r.ends(b), Step::Nothing);
    }

    /// The last session's Disconnect, admin's end or limit locks at once,
    /// whoever's it was and however long it ran.
    #[test]
    fn every_end_but_a_drop_locks_at_once() {
        let mut r = Rig::new();
        let s = r.live(&somebody());
        assert_eq!(r.later(secs(3600)).ends(s), Step::Lock(None));
        assert_eq!(r.t.due(0, r.now), Due::Gone, "and nothing waits");
    }

    // ── The grace ───────────────────────────────────────────────────────────

    /// The last session was dropped: the lock waits, and is taken once when
    /// the time is up and nobody came back.
    #[test]
    fn a_dropped_sessions_lock_waits_and_falls_when_nobody_is_back() {
        let mut r = Rig::new();
        let s = r.live(&somebody());
        let (left, turn) = r.waits(s);
        assert_eq!(left, GRACE);
        r.later(GRACE - Duration::from_millis(1));
        assert_eq!(r.t.due(turn, r.now), Due::In(Duration::from_millis(1)));
        r.later(Duration::from_millis(1));
        assert_eq!(r.t.due(turn, r.now), Due::Now(None));
        assert_eq!(r.t.due(turn, r.now), Due::Gone, "taken once");
        assert_eq!(r.t.settle(), None, "nothing is owed any more");
    }

    /// The same controller is back, connected, inside the grace: no lock, and
    /// the FIRST start's decision holds. The new session's own policy or
    /// reading would lock nothing; its normal end locks at once all the same.
    #[test]
    fn a_return_in_time_cancels_and_the_first_decision_carries() {
        for (policy, found) in [(LockOnEnd::Auto, HERE), (LockOnEnd::Never, HERE)] {
            let mut r = Rig::new();
            let who = somebody();
            let first = r.begins(Some(&who), LockOnEnd::Auto, LOCKED);
            r.t.connected(&first, r.now);
            let (_, turn) = r.waits(first);
            r.later(secs(10));
            let back = r.begins(Some(&who), policy, found);
            r.later(secs(2));
            assert!(r.t.connected(&back, r.now), "{policy:?}");
            r.later(secs(60));
            assert_eq!(r.t.due(turn, r.now), Due::Gone, "{policy:?}");
            assert_eq!(
                r.ends(back),
                Step::Lock(None),
                "{policy:?}: the lock is owed"
            );
        }
    }

    /// Only a CONNECTED return cancels. A page redialling on a network that
    /// never connects begins session after session: the first loss's time
    /// runs on, and the computer is locked with such a session still open.
    #[test]
    fn a_return_that_never_connects_cancels_and_prolongs_nothing() {
        let mut r = Rig::new();
        let who = somebody();
        let s = r.live(&who);
        let (_, turn) = r.waits(s);
        r.later(secs(8));
        let second = r.begins(Some(&who), LockOnEnd::Always, HERE);
        r.later(secs(4));
        assert_eq!(r.drops(second), Step::Nothing, "the first deadline stands");
        let third = r.begins(Some(&who), LockOnEnd::Always, HERE);
        assert_eq!(r.t.due(turn, r.now), Due::In(secs(8)));
        r.later(secs(8));
        assert_eq!(r.t.due(turn, r.now), Due::Now(None));
        assert!(!r.t.connected(&third, r.now), "too late to cancel anything");
    }

    /// The person gives up while their page redials (Disconnect): that is an
    /// end, so the lock falls at once, not when the time is up.
    #[test]
    fn a_disconnect_during_the_redial_locks_at_once() {
        let mut r = Rig::new();
        let who = somebody();
        let s = r.live(&who);
        let (_, turn) = r.waits(s);
        let second = r.begins(Some(&who), LockOnEnd::Always, HERE);
        assert_eq!(r.later(secs(5)).ends(second), Step::Lock(None));
        assert_eq!(r.t.due(turn, r.now), Due::Gone);
    }

    /// A session begun inside a grace found the screen as the grace left it.
    /// It locks at its own end, also when the lock fell before it connected,
    /// or between its reading and its start. A device whose owner chose
    /// `never` meanwhile decides nothing new.
    #[test]
    fn a_session_begun_in_the_grace_locks_at_its_own_end() {
        for (policy, last) in [
            (LockOnEnd::Auto, Step::Lock(None)),
            (LockOnEnd::Never, Step::Nothing),
        ] {
            let mut r = Rig::new();
            let who = somebody();
            let s = r.live(&who);
            let (_, turn) = r.waits(s);
            let second = r.begins(Some(&who), policy, HERE);
            r.later(GRACE);
            assert_eq!(r.t.due(turn, r.now), Due::Now(None));
            r.t.connected(&second, r.now);
            assert_eq!(r.later(secs(60)).ends(second), last, "{policy:?}");
            // Read inside the grace, begun after it.
            let third = ObjectId::new();
            let began = Began {
                who: Some(who),
                policy,
                found: HERE,
                in_grace: true,
            };
            assert_eq!(r.t.started(third, began), Step::Nothing);
            assert_eq!(r.ends(third), last, "{policy:?}");
        }
    }

    /// Another person, the same person from another org, and an outside
    /// viewer are other controllers: the lock falls before they begin, the
    /// first one's wait is over, and the caller locks.
    #[test]
    fn another_controller_takes_the_waiting_lock_first() {
        let first = somebody();
        let other_org = Controller {
            org: Some("second".into()),
            user: first.user,
        };
        for who in [Some(somebody()), Some(other_org), None] {
            let mut r = Rig::new();
            let s = r.live(&first);
            let (_, turn) = r.waits(s);
            r.later(secs(5));
            assert_eq!(r.t.meets(who.as_ref()), Meets::Other(None), "{who:?}");
            assert_eq!(r.t.due(turn, r.now), Due::Gone, "{who:?}");
            assert_eq!(r.t.meets(who.as_ref()), Meets::None, "taken once");
            let second = r.begins(who.as_ref(), LockOnEnd::Auto, HERE);
            assert_eq!(r.ends(second), Step::Nothing, "{who:?}: its own decision");
        }
    }

    /// The first controller dropped between the other's reading and their
    /// session's start: the lock falls at that start. The other read a screen
    /// the first one held open, so their own end locks too.
    #[test]
    fn a_drop_between_another_controllers_reading_and_start_still_locks() {
        let mut r = Rig::new();
        let first = r.live(&somebody());
        let who = somebody();
        assert_eq!(r.t.meets(Some(&who)), Meets::None);
        r.waits(first);
        let second = ObjectId::new();
        let began = Began {
            who: Some(who),
            policy: LockOnEnd::Auto,
            found: HERE,
            in_grace: false,
        };
        assert_eq!(r.t.started(second, began), Step::Lock(None));
        assert_eq!(r.ends(second), Step::Lock(None));
    }

    /// FR-52 — an outside viewer's drop gets no grace.
    #[test]
    fn an_outside_viewers_drop_locks_at_once() {
        let mut r = Rig::new();
        let s = r.begins(None, LockOnEnd::Always, HERE);
        r.t.connected(&s, r.now);
        assert_eq!(r.drops(s), Step::Lock(None));
    }

    /// A first session whose peer never connected had no controller to lose.
    #[test]
    fn a_session_that_never_connected_locks_at_once_when_it_fails() {
        let mut r = Rig::new();
        let s = r.begins(Some(&somebody()), LockOnEnd::Always, HERE);
        assert_eq!(r.later(secs(30)).drops(s), Step::Lock(None));
    }

    /// FR-138 — a session kept through its socket's loss has had that time:
    /// the lock waits for what is left of it, and falls at once with nothing
    /// left.
    #[test]
    fn the_time_a_session_was_kept_counts() {
        for (kept, left) in [(0, Some(20)), (15, Some(5)), (20, None), (120, None)] {
            let mut r = Rig::new();
            let s = r.live(&somebody());
            let since = r.now - secs(kept);
            let step = r.t.ended(&s, End::Dropped(since), r.now);
            match left {
                Some(left) => assert!(
                    matches!(step, Step::Wait { until, .. } if until == r.now + secs(left)),
                    "kept {kept} s: {step:?}"
                ),
                None => assert_eq!(step, Step::Lock(None), "kept {kept} s"),
            }
        }
    }

    /// A drop while another session is live changes nothing: the LAST end's
    /// own kind decides, and its controller is the one waited for.
    #[test]
    fn a_drop_while_others_are_live_leaves_the_last_end_to_decide() {
        let (a, b) = (somebody(), somebody());
        let mut r = Rig::new();
        let (first, last) = (r.live(&a), r.live(&b));
        assert_eq!(r.drops(first), Step::Nothing);
        assert_eq!(r.ends(last), Step::Lock(None));
        let (first, last) = (r.live(&a), r.live(&b));
        assert_eq!(r.ends(first), Step::Nothing);
        r.waits(last);
        assert_eq!(r.t.meets(Some(&b)), Meets::Own);
        assert_eq!(r.t.meets(Some(&a)), Meets::Other(None));
    }

    /// `never`, and an `auto` that found somebody at an open screen, owe no
    /// lock: a drop waits for nothing and locks nothing.
    #[test]
    fn a_drop_that_owes_no_lock_waits_for_nothing() {
        let mut r = Rig::new();
        for policy in [LockOnEnd::Never, LockOnEnd::Auto] {
            let s = r.begins(Some(&somebody()), policy, HERE);
            r.t.connected(&s, r.now);
            assert_eq!(r.drops(s), Step::Nothing, "{policy:?}");
        }
    }

    /// Dropped, back, dropped again: the second loss has its own time, and the
    /// first one's wait does not end it.
    #[test]
    fn a_second_drop_has_its_own_time() {
        let mut r = Rig::new();
        let who = somebody();
        let s = r.live(&who);
        let (_, first) = r.waits(s);
        r.later(secs(10));
        let s = r.live(&who);
        r.later(secs(5));
        let (left, second) = r.waits(s);
        assert_eq!(left, GRACE);
        r.later(secs(5));
        assert_eq!(r.t.due(first, r.now), Due::Gone);
        assert_eq!(r.t.due(second, r.now), Due::In(secs(15)));
    }

    /// A stop, a sleep, an exit and the switch turned off take a lock that
    /// waits. After a stop, during a sleep and with the switch off a drop
    /// locks at once; after the wake, and with the switch on again, it waits.
    #[test]
    fn leaving_or_switched_off_takes_the_lock_now() {
        type Leave = fn(&mut Tracker) -> Option<Target>;
        type Back = Option<Leave>;
        let cases: [(&str, Leave, Back, bool); 4] = [
            ("exit", |t| t.settle(), None, true),
            ("stop", |t| t.stop(), None, false),
            ("sleep", |t| t.sleep(true), Some(|t| t.sleep(false)), false),
            (
                "switch",
                |t| t.set_on(false),
                Some(|t| t.set_on(true)),
                false,
            ),
        ];
        for (name, leave, back, waits_after) in cases {
            let mut r = Rig::new();
            assert_eq!(leave(&mut r.t), None, "{name}: nothing waits");
            if let Some(back) = back {
                assert_eq!(back(&mut r.t), None, "{name}");
            }
            if name != "stop" {
                let s = r.live(&somebody());
                let (_, turn) = r.waits(s);
                assert_eq!(leave(&mut r.t), Some(None), "{name}: the lock that waits");
                assert_eq!(r.t.due(turn, r.now), Due::Gone, "{name}: taken once");
            }
            let s = r.live(&somebody());
            let step = r.drops(s);
            assert_eq!(
                matches!(step, Step::Wait { .. }),
                waits_after,
                "{name}: {step:?}"
            );
            if let Some(back) = back {
                assert_eq!(back(&mut r.t), None, "{name}");
                let s = r.live(&somebody());
                r.waits(s);
            }
        }
        // A stop that finds a lock waiting.
        let mut r = Rig::new();
        let s = r.live(&somebody());
        r.waits(s);
        assert_eq!(r.t.stop(), Some(None));
    }

    /// A lock owed by a session dropped while another was being set up is not
    /// left with nobody when that one's answer never leaves. A session whose
    /// peer HAD connected keeps its say through a re-offer that failed.
    #[test]
    fn an_aborted_answer_leaves_no_owed_lock_behind() {
        let mut r = Rig::new();
        let first = r.live(&somebody());
        let second = r.begins(Some(&somebody()), LockOnEnd::Never, HERE);
        assert_eq!(r.drops(first), Step::Nothing, "the second is live");
        assert_eq!(r.t.forget(&second), Step::Lock(None));
        let who = somebody();
        let s = r.live(&who);
        assert_eq!(r.t.forget(&s), Step::Nothing, "it was live before");
        let (_, turn) = r.waits(s);
        // A redial given up inside that wait leaves it to run on.
        let redial = r.begins(Some(&who), LockOnEnd::Always, HERE);
        assert_eq!(r.t.forget(&redial), Step::Nothing);
        assert_eq!(r.t.due(turn, r.now), Due::In(GRACE));
    }

    // ── The server's word ───────────────────────────────────────────────────

    /// What the device makes of the server's `rc:terminate`: a drop only for
    /// a word that says so, or for a peer or a socket it knows is lost. An
    /// unknown word is an end like any other.
    #[test]
    fn the_servers_end_is_a_drop_only_when_something_was_lost() {
        use EndReason::*;
        let now = Instant::now() + secs(3600);
        let kept = now - secs(30);
        let up = Held {
            connected: true,
            kept_since: None,
        };
        let lost = Held::default();
        let held = Held {
            connected: true,
            kept_since: Some(kept),
        };
        for (reason, limit, table, want) in [
            // The person's own Disconnect, as every page and server says it.
            (ControllerHangup, None, up, End::AtOnce),
            (ControllerHangup, None, lost, End::AtOnce),
            (ControllerHangup, None, held, End::AtOnce),
            (ControllerHangup, Some("a_later_word"), up, End::AtOnce),
            // The page redials, or the server lost the page.
            (ControllerHangup, Some("redial"), up, End::Dropped(now)),
            (ControllerHangup, Some("redial"), lost, End::Dropped(now)),
            (ControllerHangup, Some("redial"), held, End::Dropped(kept)),
            (
                ControllerHangup,
                Some("hold_expired"),
                up,
                End::Dropped(now),
            ),
            // This device's own peer failed: the server's echo of its end.
            (Error, None, lost, End::Dropped(now)),
            (Error, Some("no_path"), lost, End::Dropped(now)),
            (Error, Some("no_path_mesh_off"), lost, End::Dropped(now)),
            (Error, None, up, End::AtOnce),
            (Error, Some("no_common_codec"), lost, End::AtOnce),
            // The server let a kept session go; with nothing kept it is the
            // device's removal.
            (AgentDisconnect, None, held, End::Dropped(kept)),
            (AgentDisconnect, None, up, End::AtOnce),
            (AgentDisconnect, None, lost, End::AtOnce),
        ] {
            assert_eq!(
                by_server(reason, limit, table, now),
                want,
                "{reason:?} {limit:?} {table:?}"
            );
        }
        // An end somebody decided is one whatever else is said or lost.
        for reason in [
            AgentHangup,
            UserDenied,
            ConsentTimeout,
            NoPromptSurface,
            AdminTerminated,
            IdleTimeout,
            HostDisconnect,
        ] {
            for limit in [None, Some("redial"), Some("max_duration"), Some("idle")] {
                for table in [up, lost, held] {
                    assert_eq!(
                        by_server(reason, limit, table, now),
                        End::AtOnce,
                        "{reason:?} {limit:?} {table:?}"
                    );
                }
            }
        }
    }

    // ── The keeper: the wait, and the call that locks ───────────────────────

    /// How long a cell waits for what must happen.
    const WITHIN: Duration = Duration::from_secs(20);

    /// A keeper whose lock call counts and locks nothing.
    fn counting(grace: Duration) -> (Arc<Keeper>, Arc<AtomicUsize>) {
        let locks = Arc::new(AtomicUsize::new(0));
        let call = Arc::clone(&locks);
        let keeper = Keeper::new(
            grace,
            Arc::new(|| None),
            Arc::new(move |_| {
                call.fetch_add(1, Ordering::SeqCst);
                Ok(Fell::Locked)
            }),
        );
        (keeper, locks)
    }

    fn goes_live(keeper: &Arc<Keeper>, who: &Controller) -> ObjectId {
        let s = ObjectId::new();
        let in_grace = keeper.meets(Some(who)) == Meets::Own;
        let began = Began {
            who: Some(who.clone()),
            policy: LockOnEnd::Always,
            found: HERE,
            in_grace,
        };
        keeper.started(s, began);
        keeper.connected(s);
        s
    }

    /// `locks` reads `n` within [`WITHIN`].
    #[track_caller]
    fn comes_to(locks: &AtomicUsize, n: usize) {
        let until = Instant::now() + WITHIN;
        while locks.load(Ordering::SeqCst) != n {
            assert!(
                Instant::now() < until,
                "{} locks, not {n}",
                locks.load(Ordering::SeqCst)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Nobody asks for it again: the lock falls by itself once the time is
    /// up, not before, and once.
    #[test]
    fn the_wait_ends_in_the_lock_by_itself() {
        const SHORT: Duration = Duration::from_millis(400);
        let (keeper, locks) = counting(SHORT);
        let s = goes_live(&keeper, &somebody());
        let dropped = Instant::now();
        keeper.ended(s, End::Dropped(dropped));
        while dropped.elapsed() < SHORT / 2 {
            assert_eq!(
                locks.load(Ordering::SeqCst),
                0,
                "locked {:?} after the drop",
                dropped.elapsed()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        comes_to(&locks, 1);
        assert!(dropped.elapsed() >= SHORT, "{:?}", dropped.elapsed());
        std::thread::sleep(SHORT);
        assert_eq!(locks.load(Ordering::SeqCst), 1, "once");
    }

    /// Back in time: the screen stays open past the first deadline, and the
    /// lock comes with that session's end.
    #[test]
    fn a_return_leaves_the_screen_open_until_that_session_ends() {
        const SHORT: Duration = Duration::from_millis(400);
        let (keeper, locks) = counting(SHORT);
        let who = somebody();
        let s = goes_live(&keeper, &who);
        keeper.ended(s, End::Dropped(Instant::now()));
        let back = goes_live(&keeper, &who);
        std::thread::sleep(SHORT * 3);
        assert_eq!(locks.load(Ordering::SeqCst), 0, "locked under a session");
        keeper.ended(back, End::AtOnce);
        comes_to(&locks, 1);
    }

    /// A process that leaves takes the lock with it and waits for the call,
    /// bounded; with nothing waiting it waits for nothing.
    #[test]
    fn a_leaving_process_takes_the_lock_and_waits_for_it() {
        let (keeper, locks) = counting(secs(600));
        assert!(keeper.settle("test").wait(Duration::ZERO), "nothing waits");
        assert_eq!(locks.load(Ordering::SeqCst), 0);
        type Leave = fn(&Arc<Keeper>) -> Settling;
        let leaves: [(&str, Leave); 3] = [
            ("exit", |k| k.settle("test")),
            ("sleep", |k| k.sleep(true)),
            ("stop", |k| k.stop()),
        ];
        for (n, (name, leave)) in leaves.into_iter().enumerate() {
            let s = goes_live(&keeper, &somebody());
            keeper.ended(s, End::Dropped(Instant::now()));
            assert_eq!(locks.load(Ordering::SeqCst), n, "{name}: the lock waits");
            assert!(leave(&keeper).wait(WITHIN), "{name}");
            assert_eq!(locks.load(Ordering::SeqCst), n + 1, "{name}");
            drop(keeper.sleep(false));
        }
        // A call that does not come back holds a leaving process for its
        // bound only.
        let (stuck, let_go) = crate::lock_state::stand_in::Stuck::new();
        let keeper = Keeper::new(
            secs(600),
            Arc::new(|| None),
            Arc::new(move |_| {
                stuck.wait();
                Ok(Fell::Locked)
            }),
        );
        let s = goes_live(&keeper, &somebody());
        keeper.ended(s, End::Dropped(Instant::now()));
        assert!(!keeper.stop().wait(Duration::from_millis(50)));
        drop(let_go);
    }

    // ── Which session a waiting lock is for ─────────────────────────────────

    /// A Linux seat: the session its screen shows, which a switch to another
    /// console changes, and what the lock was called for. A lock for no named
    /// session takes the one shown then, as `loginctl`'s does.
    #[derive(Default)]
    struct Seat {
        shows: Mutex<Option<&'static str>>,
        looks: AtomicUsize,
        locked: Mutex<Vec<Option<String>>>,
    }

    impl Seat {
        fn showing(session: &'static str) -> Arc<Self> {
            let seat = Arc::<Self>::default();
            seat.switches_to(Some(session));
            seat
        }

        fn switches_to(&self, session: Option<&'static str>) {
            *self.shows.lock().unwrap() = session;
        }

        fn shown(&self) -> Option<String> {
            self.shows.lock().unwrap().map(str::to_owned)
        }

        fn keeper(self: &Arc<Self>, grace: Duration) -> Arc<Keeper> {
            let (looked, locked) = (Arc::clone(self), Arc::clone(self));
            Keeper::new(
                grace,
                Arc::new(move || {
                    looked.looks.fetch_add(1, Ordering::SeqCst);
                    looked.shown()
                }),
                Arc::new(move |left| {
                    let session = left.map(str::to_owned).or_else(|| locked.shown());
                    locked.locked.lock().unwrap().push(session);
                    Ok(Fell::Locked)
                }),
            )
        }

        /// The one session that was locked, once a lock fell.
        #[track_caller]
        fn the_one_locked(&self) -> Option<String> {
            let until = Instant::now() + WITHIN;
            while self.locked.lock().unwrap().is_empty() {
                assert!(Instant::now() < until, "nothing was locked");
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut locked = self.locked.lock().unwrap();
            assert_eq!(locked.len(), 1, "locked once: {locked:?}");
            locked.pop().unwrap()
        }
    }

    /// `who`'s session goes live and is dropped, and the wait has read which
    /// session it left on the screen.
    fn drops_and_waits(keeper: &Arc<Keeper>, who: &Controller) {
        let s = goes_live(keeper, who);
        keeper.ended(s, End::Dropped(Instant::now()));
        let until = Instant::now() + WITHIN;
        while !keeper.knows_what_was_left() {
            assert!(
                Instant::now() < until,
                "the wait did not read what was left"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The controller was dropped from session `c1`, and inside the wait
    /// somebody at the computer switches the screen to a console of its own
    /// (`tty3`). However that wait's lock is then taken, it is taken on
    /// `c1`, which one key press brings back: not on what the screen shows.
    #[test]
    fn a_lock_that_waited_is_for_the_session_the_drop_left() {
        type Out = fn(&Arc<Keeper>, &Controller);
        const LONG: Duration = Duration::from_secs(600);
        let ways: [(&str, Duration, Out); 8] = [
            ("nobody back", Duration::from_millis(400), |_, _| {}),
            ("another controller's start", LONG, |k, _| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                let start = runtime.block_on(start_after(
                    k,
                    WITHIN,
                    (LockOnEnd::Never, None, Some(somebody())),
                    |_| async { true },
                    async { (HERE, "-", "-") },
                ));
                assert!(!start.in_grace);
            }),
            (
                "another controller, past their start's reading",
                LONG,
                |k, _| {
                    let began = Began {
                        who: Some(somebody()),
                        policy: LockOnEnd::Never,
                        found: HERE,
                        in_grace: false,
                    };
                    k.started(ObjectId::new(), began);
                },
            ),
            ("a Disconnect during the redial", LONG, |k, who| {
                let s = ObjectId::new();
                let began = Began {
                    who: Some(who.clone()),
                    policy: LockOnEnd::Never,
                    found: HERE,
                    in_grace: true,
                };
                k.started(s, began);
                k.ended(s, End::AtOnce);
            }),
            ("an exit", LONG, |k, _| {
                assert!(k.settle("test").wait(WITHIN));
            }),
            ("a stop", LONG, |k, _| assert!(k.stop().wait(WITHIN))),
            ("a sleep", LONG, |k, _| assert!(k.sleep(true).wait(WITHIN))),
            ("the switch turned off", LONG, |k, _| k.set_on(false)),
        ];
        let mut wrong = Vec::new();
        for (name, grace, way_out) in ways {
            let seat = Seat::showing("c1");
            let keeper = seat.keeper(grace);
            let who = somebody();
            drops_and_waits(&keeper, &who);
            seat.switches_to(Some("tty3"));
            way_out(&keeper, &who);
            let locked = seat.the_one_locked();
            if locked.as_deref() != Some("c1") {
                wrong.push((name, locked));
            }
        }
        assert!(wrong.is_empty(), "locked something else: {wrong:?}");
    }

    /// Another controller's start waits until the session that is LOCKED reads
    /// locked, whatever the screen shows by then. Where that one has signed
    /// out nothing is owed any more: the start waits for nothing, and its own
    /// end decides by what it found.
    #[tokio::test]
    async fn another_controllers_start_watches_the_session_that_is_locked() {
        let seat = Seat::showing("c1");
        let keeper = seat.keeper(secs(600));
        drops_and_waits(&keeper, &somebody());
        seat.switches_to(Some("tty3"));
        let watched = Mutex::new(Vec::new());
        let ask = (LockOnEnd::Auto, None, Some(somebody()));
        let start = start_after(
            &keeper,
            WITHIN,
            ask.clone(),
            |left| {
                let mut watched = watched.lock().unwrap();
                watched.push(left);
                let reads_locked = watched.len() == 3;
                async move { reads_locked }
            },
            async { (HERE, "unlocked", "hint") },
        )
        .await;
        let watched = watched.into_inner().unwrap();
        assert_eq!(watched, vec![Some("c1".to_owned()); 3]);
        assert!(!start.in_grace, "it fell, so nothing is owed");

        let gone = Keeper::new(
            secs(600),
            Arc::new(|| Some("c1".into())),
            Arc::new(|_| Ok(Fell::SignedOut)),
        );
        drops_and_waits(&gone, &somebody());
        let start = start_after(
            &gone,
            WITHIN,
            ask,
            |left| async move { panic!("waited for {left:?}, which has signed out") },
            async { (HERE, "unlocked", "hint") },
        )
        .await;
        assert!(!start.in_grace, "nothing is owed");
    }

    /// Dropped, back, on to another session, dropped again: the lock is for
    /// what the SECOND drop left.
    #[test]
    fn a_second_drops_lock_is_for_what_it_left_itself() {
        let seat = Seat::showing("c1");
        let keeper = seat.keeper(secs(600));
        let who = somebody();
        drops_and_waits(&keeper, &who);
        seat.switches_to(Some("c2"));
        drops_and_waits(&keeper, &who);
        seat.switches_to(Some("tty3"));
        assert!(keeper.stop().wait(WITHIN));
        assert_eq!(seat.the_one_locked().as_deref(), Some("c2"));
    }

    /// A lock that does not wait is for the session the screen shows when it
    /// is called, as before #4853, and nothing is read for it: an end, a
    /// return's own end, and a drop with the switch off. So is one that waited
    /// where nothing could be read when its wait began.
    #[test]
    fn any_other_lock_is_for_the_screen_as_it_is() {
        let who = somebody();
        let seat = Seat::showing("c1");
        let keeper = seat.keeper(secs(600));
        let s = goes_live(&keeper, &who);
        seat.switches_to(Some("c2"));
        keeper.ended(s, End::AtOnce);
        assert_eq!(seat.the_one_locked().as_deref(), Some("c2"));
        keeper.set_on(false);
        let s = goes_live(&keeper, &who);
        seat.switches_to(Some("c3"));
        keeper.ended(s, End::Dropped(Instant::now()));
        assert_eq!(seat.the_one_locked().as_deref(), Some("c3"));
        assert_eq!(seat.looks.load(Ordering::SeqCst), 0, "read for no wait");
        keeper.set_on(true);
        drops_and_waits(&keeper, &who);
        let back = goes_live(&keeper, &who);
        seat.switches_to(Some("c4"));
        keeper.ended(back, End::AtOnce);
        assert_eq!(seat.the_one_locked().as_deref(), Some("c4"));
        let s = goes_live(&keeper, &who);
        seat.switches_to(None);
        keeper.ended(s, End::Dropped(Instant::now()));
        comes_to(&seat.looks, 2);
        seat.switches_to(Some("c5"));
        assert!(keeper.stop().wait(WITHIN));
        assert_eq!(seat.the_one_locked().as_deref(), Some("c5"));
    }
}
