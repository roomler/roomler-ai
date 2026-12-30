// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5196 — when the per-Machine MSI stops the `Roomler` service before Windows
//! Installer looks for files in use, and how the service comes back. The reasons
//! are in the crate's head. This is the decision, on a [`Machine`] the tests
//! script; `service.rs` has the live one.

use std::time::Duration;

/// The immediate action before `InstallValidate`.
pub const STOP_ACTION: &str = "StopServiceFirst";
/// The two that run as the install ends, one an ending.
pub const BACK_ACTIONS: [(&str, &str); 2] = [
    ("StartServiceAfterError", "error"),
    ("StartServiceAfterCancel", "cancel"),
];
/// Set while the service is down because [`STOP_ACTION`] stopped it. Its name has
/// lowercase letters, so no command line sets it.
pub const STOPPED_PROPERTY: &str = "RoomlerServiceStopped";

/// How long the action waits for the program of ours that started `msiexec` to be
/// gone. The updater starts the watcher of its install up to 5.3 s after `msiexec`: a
/// stop before its worker is gone could leave the install unwatched. That took 11 s on
/// one PC (seven updates), and 32 s on one that routes for its network, with 0.4.258
/// (#5223). This is more than twice that, and the service runs meanwhile.
pub const LAUNCHER_BOUND: Duration = Duration::from_secs(75);
/// How long the action watches who else is at our files before it stops the service.
/// Whoever is there at the stop is there at the look, for which the service is away.
/// Nothing is offline meanwhile.
pub const QUIET: Duration = Duration::from_secs(3);
/// Somebody else has left when nobody was seen for this long: a scanner opens one file
/// after another.
pub const PASSED: Duration = Duration::from_millis(1500);
/// Somebody seen once may be back a moment later, or at a rhythm of its own: 10 s is a
/// common one. The service is stopped when nobody has come back for this long.
pub const ROUND: Duration = Duration::from_secs(11);
/// How often the desktop app of a signed-in person runs `roomlerd service status`
/// (`pollStatus`, `front/app.js`), from the tray too: a run of our program that is the
/// app's own, whoever started the app, 12 ms to 0.5 s long. So the next one is known, and
/// the stop goes between two. While the service is away it keeps that clock, with a second
/// run right behind each. Since #5204 the app asks for itself and starts nothing: this is
/// for an older one, which runs on through the update that brings the newer.
pub const APP_ROUND: Duration = Duration::from_secs(10);
/// How long an app is watched whose runs do not show. In one round it was missed; after
/// two it asks nothing.
const APP_ASKS_NOTHING: Duration = Duration::from_secs(22);
/// How long the app's next run has to be off then: the stop and both looks, with room.
pub const CLEAR_FOR: Duration = Duration::from_secs(4);
/// How late such a run can be.
const LATE: Duration = Duration::from_secs(1);
/// How soon the second run comes behind the first while the service is away: 16 ms at
/// most on a test machine, up to 0.8 s reckoned for a very busy PC. At the stop the
/// app's next run is 4 s off or more, so this matters only after a slow one.
const SECOND_RUN: Duration = Duration::from_secs(1);
/// How long another program may keep a file of ours open, or open one after another,
/// before the action leaves the service running.
pub const LET_GO_BOUND: Duration = Duration::from_secs(5);
/// How long the action looks for its moment in all, once the launcher is gone.
pub const AGAIN_BOUND: Duration = Duration::from_secs(25);
/// From the stop to the end of the service's host: what the step that stops the
/// service gives it (`STOP_WAIT_BOUND`, `win_service/lifecycle.rs`).
pub const STOP_BOUND: Duration = Duration::from_secs(42);
/// The same as [`LET_GO_BOUND`] once the service is down, so it is shorter.
pub const CAME_BOUND: Duration = Duration::from_secs(2);
/// How soon the app's next run has to be due to be waited for once the service is down:
/// the looks are then a few tenths of a second off, with room.
const LOOKS: Duration = Duration::from_secs(2);
/// How long a start waits for RUNNING.
pub const START_BOUND: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
/// How many of those who were at our files a line names.
const NAMED: usize = 5;
/// Between two questions who has our files open. A visit can be as short.
const ASK_EVERY: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    StartPending,
    StopPending,
    Running,
}

/// A process that has one of our files open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub pid: u32,
    /// The service's host, or a program of ours it started, itself or through programs
    /// of ours alone.
    pub ours: bool,
    /// The desktop app, or a program it started.
    pub app: bool,
    pub name: String,
    /// The program that started it, while that runs: it says whose a `roomlerd.exe` is.
    pub parent: Option<String>,
}

pub trait Machine {
    fn now(&self) -> Duration;
    fn sleep(&self, how_long: Duration);
    fn log(&self, line: &str);
    /// The program of ours that started this install's `msiexec`, while it runs.
    fn launcher(&self) -> Option<u32>;
    /// Whether a desktop app that runs our program for the service's state runs, in
    /// anybody's session.
    fn app_runs(&self) -> bool;
    /// The pid of the service's host, where the service runs, may be stopped by
    /// this install and could be started again. Otherwise the reason.
    fn stoppable(&self) -> Result<u32, String>;
    /// Whether the service's entry is not marked for deletion: a marked one goes when
    /// its service stops. The question is a change that changes nothing, so it is put
    /// before the watch and before the stop, not with every look.
    fn changeable(&self) -> Result<(), String>;
    fn state(&self) -> Result<State, String>;
    /// Let this time pass, and see what the desktop app runs meanwhile.
    fn watch(&self, how_long: Duration);
    /// The desktop app's runs of a program of ours since the last answer. One lives for
    /// as little as 12 ms, so it can be over by now.
    fn runs(&self) -> Vec<User>;
    /// Every process that has a file of ours open, and [`runs`](Self::runs) too.
    fn users(&self, host: u32) -> Result<Vec<User>, String>;
    fn stop(&self) -> Result<(), String>;
    fn start(&self) -> Result<(), String>;
    /// Keep [`STOPPED_PROPERTY`] for the end of the install.
    fn remember(&self, stopped: bool) -> Result<(), String>;
}

fn name(user: &User) -> String {
    let parent = user.parent.as_deref().unwrap_or("gone");
    format!("{} ({}, parent {parent})", user.name, user.pid)
}

/// Stop the service, where that spares Windows Installer its look. Every other
/// outcome leaves the service running, for the step that stops it later.
pub fn stop_first(m: &impl Machine) {
    match stop(m) {
        Ok(line) => m.log(&format!("stop: {line}")),
        Err(why) => m.log(&format!(
            "stop: {why}. The service's own step stops it later, as before"
        )),
    }
}

/// The moment to stop the service.
struct Quiet {
    host: u32,
    /// Waited for the launcher.
    launcher: Duration,
    /// Waited in all.
    watched: Duration,
    /// Who else was at our files meanwhile.
    visits: Visits,
    app: bool,
}

/// A time somebody else spent at our files.
struct Stay {
    since: Duration,
    last: Duration,
    /// The desktop app's, whoever else was there with it.
    app: bool,
}

#[derive(Default)]
struct Visits {
    stays: Vec<Stay>,
    who: Vec<String>,
}

impl Visits {
    /// `others` were there between `from` and `to`.
    #[allow(
        clippy::unchecked_time_subtraction,
        reason = "m.now() only goes forward, and what is taken off it was read from it before"
    )]
    fn saw(&mut self, others: &[&User], from: Duration, to: Duration) {
        if others.is_empty() {
            return;
        }
        if self
            .stays
            .last()
            .is_none_or(|stay| from - stay.last >= PASSED)
        {
            self.stays.push(Stay {
                since: from,
                last: to,
                app: false,
            });
        }
        if let Some(stay) = self.stays.last_mut() {
            stay.last = to;
            stay.app |= others.iter().any(|u| u.app);
        }
        for user in others {
            let name = name(user);
            if self.who.len() < NAMED && !self.who.contains(&name) {
                self.who.push(name);
            }
        }
    }

    /// Whether the app's next run is due before `ahead` is over, or a little late.
    fn due(&self, now: Duration, ahead: Duration) -> bool {
        let soon = now.saturating_sub(LATE)..now + ahead;
        let mut polls = self.stays.iter().filter(|stay| stay.app);
        polls.any(|stay| soon.contains(&(stay.since + APP_ROUND)))
    }

    /// Whether a run of the app's was there so shortly before that the second one behind it
    /// can still come: the service is away.
    #[allow(
        clippy::unchecked_time_subtraction,
        reason = "m.now() only goes forward, and what is taken off it was read from it before"
    )]
    fn second_due(&self, now: Duration) -> bool {
        let last = self.stays.last();
        last.is_some_and(|stay| stay.app && now - stay.last < SECOND_RUN)
    }
}

/// Wait until the program that started this install is gone, and for a moment at which
/// nobody else is at our files nor is due there. Whatever does not come to that leaves
/// the service running.
#[allow(
    clippy::unchecked_time_subtraction,
    reason = "m.now() only goes forward, and what is taken off it was read from it before"
)]
fn a_quiet_moment(m: &impl Machine) -> Result<Quiet, String> {
    m.stoppable()?;
    m.changeable()?;
    let began = m.now();
    let app = m.app_runs();
    let mut launcher_for = Duration::ZERO;
    let mut launcher = None;
    let mut visits = Visits::default();
    loop {
        let asked = m.now();
        // It can be a run of the app's, and then the first answer after its end has it too.
        let before = std::mem::replace(&mut launcher, m.launcher());
        let host = m.stoppable()?;
        let users = m.users(host)?;
        if users.is_empty() {
            return Err("no file of ours is in use".to_string());
        }
        let not_ours = |u: &&User| !u.ours && Some(u.pid) != launcher.or(before);
        let others: Vec<&User> = users.iter().filter(not_ours).collect();
        let now = m.now();
        visits.saw(&others, asked, now);
        let stays = &visits.stays;
        let who = || visits.who.join(", ");
        if let Some(pid) = launcher {
            launcher_for = now - began;
            if launcher_for >= LAUNCHER_BOUND {
                return Err(format!(
                    "the program of ours that started this install ({pid}) still runs"
                ));
            }
        } else {
            let stranger = stays.iter().rfind(|stay| !stay.app).map(|stay| stay.last);
            let watched = match stranger {
                Some(last) => now - last >= ROUND,
                None if app && stays.is_empty() => now - began >= APP_ASKS_NOTHING,
                None => now - began >= QUIET,
            };
            let passed = stays.last().is_none_or(|stay| now - stay.last >= PASSED);
            if watched && passed && !visits.due(now, CLEAR_FOR) {
                return Ok(Quiet {
                    host,
                    launcher: launcher_for,
                    watched: now - began,
                    visits,
                    app,
                });
            }
            let look = "so Windows Installer looks for it either way";
            if let Some(stay) = stays.last()
                && !others.is_empty()
                && now - stay.since >= LET_GO_BOUND
            {
                return Err(format!(
                    "another program has had files of ours open for {:.0} s, {look}: {}",
                    (now - stay.since).as_secs_f32(),
                    who()
                ));
            }
            if now >= began + launcher_for + AGAIN_BOUND {
                return Err(format!(
                    "another program opens a file of ours again and again, {look}: {}, visits: {} in {:.0} s",
                    who(),
                    stays.len(),
                    (now - began).as_secs_f32()
                ));
            }
        }
        m.watch(ASK_EVERY);
    }
}

#[allow(
    clippy::unchecked_time_subtraction,
    reason = "m.now() only goes forward, and what is taken off it was read from it before"
)]
fn stop(m: &impl Machine) -> Result<String, String> {
    let Quiet {
        host,
        launcher,
        watched,
        mut visits,
        app,
    } = a_quiet_moment(m)?;
    let seen = match visits.stays.len() {
        0 if app => "nobody else, and the desktop app runs".to_string(),
        0 => "nobody else".to_string(),
        n => format!("{}, visits: {n}", visits.who.join(", ")),
    };
    m.changeable()?;
    m.remember(true)?;
    let began = m.now();
    if let Err(why) = m.stop() {
        m.remember(false)?;
        return Err(why);
    }
    while m.state()? != State::Stopped {
        if m.now() - began >= STOP_BOUND {
            return Err(format!(
                "the service did not stop within {} s",
                STOP_BOUND.as_secs()
            ));
        }
        m.watch(POLL);
        let (runs, now) = (m.runs(), m.now());
        visits.saw(&runs.iter().collect::<Vec<_>>(), now, now);
    }
    let stopped = m.now();
    // STOPPED is not enough: the host and what it started have our files open until
    // they are gone, a moment later. Whoever else is there now came since the question
    // above, or is a program of ours the service does not end.
    let (mut host_gone, mut others_since) = (None, None);
    loop {
        let asked = m.now();
        let users = match m.users(host) {
            Ok(users) => users,
            Err(why) => return Err(back_at_once(m, &why)),
        };
        let now = m.now();
        let runs: Vec<&User> = users.iter().filter(|u| u.app).collect();
        visits.saw(&runs, asked, now);
        if users.iter().any(|u| u.pid == host) && now - began < STOP_BOUND {
            m.watch(ASK_EVERY);
            continue;
        }
        let gone = *host_gone.get_or_insert(now);
        if users.is_empty() {
            others_since = None;
            // The stop took so long that the app's next run is due at the looks, or its
            // second one is.
            let waited = now - gone;
            let first = visits.due(now, LOOKS) && waited < LOOKS + LATE;
            let second = visits.second_due(now) && waited < LOOKS + LATE + SECOND_RUN;
            if !first && !second {
                return Ok(format!(
                    "the service is stopped, {:.1} s after it was asked to, its processes were gone {:.1} s later, and nobody has a file of ours open ({:.1} s waited before for the program that started this install, {:.1} s in all; at our files meanwhile: {seen})",
                    (stopped - began).as_secs_f32(),
                    (m.now() - stopped).as_secs_f32(),
                    launcher.as_secs_f32(),
                    watched.as_secs_f32()
                ));
            }
        } else if now - *others_since.get_or_insert(now) >= CAME_BOUND {
            let names: Vec<String> = users.iter().map(name).collect();
            let why = format!("a file of ours is open: {}", names.join(", "));
            return Err(back_at_once(m, &why));
        }
        m.watch(ASK_EVERY);
    }
}

/// The look comes after all, and it can take minutes: not with the service down.
fn back_at_once(m: &impl Machine, why: &str) -> String {
    match start(m).and_then(|said| m.remember(false).map(|()| said)) {
        Ok(said) => format!("with the service stopped, {why}; {said}"),
        Err(e) => format!("with the service stopped, {why}; starting it again failed: {e}"),
    }
}

/// As an install ends that did not go through: the service runs again, where
/// [`stop_first`] stopped it. After a rollback it can run already.
pub fn start_again(m: &impl Machine) {
    match start(m) {
        Ok(said) => m.log(&format!("back: {said}")),
        Err(why) => m.log(&format!("back: the service does not run: {why}")),
    }
}

#[allow(
    clippy::unchecked_time_subtraction,
    reason = "m.now() only goes forward, and what is taken off it was read from it before"
)]
fn start(m: &impl Machine) -> Result<String, String> {
    let began = m.now();
    let mut asked = false;
    loop {
        match m.state()? {
            State::Running if asked => {
                return Ok(format!(
                    "the service runs again after {:.1} s",
                    (m.now() - began).as_secs_f32()
                ));
            }
            State::Running => return Ok("the service runs already".to_string()),
            State::Stopped if !asked => {
                m.start()?;
                asked = true;
            }
            State::Stopped => return Err("it stopped again".to_string()),
            State::StartPending | State::StopPending => {}
        }
        if m.now() - began >= STOP_BOUND + START_BOUND {
            return Err("it did not come up in time".to_string());
        }
        m.sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const HOST: u32 = 10;

    /// A machine on a clock of its own. `holder` has a file of ours open from one
    /// moment to another.
    struct Script {
        now: Cell<Duration>,
        state: Cell<State>,
        /// When the state it is changing to is reached.
        settles: Cell<Option<(Duration, State)>>,
        stop_takes: Duration,
        host_lingers: Duration,
        stopped_at: Cell<Option<Duration>>,
        launcher_until: Duration,
        holder: Option<(Duration, Duration)>,
        /// Comes every so often, for so long, the first time at a moment of its own.
        visitor: Option<(Duration, Duration, Duration)>,
        /// And from here on no more: the app is closed.
        closed_at: Duration,
        /// The desktop app runs, and the visitor is its poll. Somebody looks at each new
        /// process, and so opens our file so long before it.
        polls: bool,
        looked_at: Duration,
        app: bool,
        /// How long the second run is that follows a poll while the service is away, and how
        /// long after it.
        second: Duration,
        gap: Duration,
        asked_to_stop: Cell<Option<Duration>>,
        /// How long a question takes. It sees one moment, its first; the lists go on.
        question: Duration,
        /// Until when nobody sees any of the app's runs.
        blind: Duration,
        /// Those in the lists since the last answer.
        runs: RefCell<Vec<User>>,
        /// The launcher is no child of the service: somebody ran it by hand, or in the app.
        launcher_by_hand: bool,
        launcher_by_app: bool,
        /// From the stop on, however long it took to come to it.
        holder_after_the_stop: bool,
        stoppable: Result<u32, String>,
        /// From when the service is disabled, and from when its entry is marked for
        /// deletion.
        disabled: Option<Duration>,
        marked: Option<Duration>,
        /// How often it was asked for that mark.
        asked_to_change: Cell<u32>,
        users_fail_after_the_stop: bool,
        start_fails: bool,
        remembered: Cell<bool>,
        did: RefCell<Vec<String>>,
    }

    impl Default for Script {
        fn default() -> Self {
            Self {
                now: Cell::new(Duration::ZERO),
                state: Cell::new(State::Running),
                settles: Cell::new(None),
                stop_takes: Duration::from_millis(700),
                host_lingers: Duration::from_millis(300),
                stopped_at: Cell::new(None),
                launcher_until: Duration::ZERO,
                holder: None,
                visitor: None,
                closed_at: Duration::MAX,
                polls: false,
                looked_at: Duration::from_millis(40),
                app: false,
                second: Duration::ZERO,
                gap: Duration::ZERO,
                asked_to_stop: Cell::new(None),
                question: Duration::ZERO,
                blind: Duration::ZERO,
                runs: RefCell::new(Vec::new()),
                launcher_by_hand: false,
                launcher_by_app: false,
                holder_after_the_stop: false,
                stoppable: Ok(HOST),
                disabled: None,
                marked: None,
                asked_to_change: Cell::new(0),
                users_fail_after_the_stop: false,
                start_fails: false,
                remembered: Cell::new(false),
                did: RefCell::new(Vec::new()),
            }
        }
    }

    impl Script {
        fn did(&self, what: &str) {
            self.did.borrow_mut().push(what.to_string());
        }
        fn acts(&self) -> Vec<String> {
            let did = self.did.borrow();
            did.iter().filter(|d| !d.contains(':')).cloned().collect()
        }
        fn visited_at(&self, at: Duration) -> bool {
            self.visit_at(at).is_some()
        }
        /// Which visit is on then, counted from the first; the second run of a poll counts
        /// for itself.
        fn visit_at(&self, at: Duration) -> Option<u32> {
            let (every, long, first) = self.visitor?;
            let round = (at.checked_sub(first)?.as_millis() / every.as_millis()) as u32;
            let ends = first + every * round + long;
            if ends >= self.closed_at {
                return None;
            }
            // The poll asks for the service as it ends.
            let away = self.asked_to_stop.get().is_some_and(|stop| ends >= stop);
            let second = ends + self.gap;
            match at {
                _ if at < ends => Some(2 * round),
                _ if away && (second..second + self.second).contains(&at) => Some(2 * round + 1),
                _ => None,
            }
        }
        /// The desktop app's run of our program then, as a list of the processes has it.
        fn run_at(&self, at: Duration) -> Option<User> {
            if !self.polls || at < self.blind {
                return None;
            }
            let visit = self.visit_at(at)?;
            self.visit_at(at.saturating_sub(self.looked_at))?;
            Some(app_run(100 + visit))
        }
        fn said(&self) -> String {
            self.did.borrow().last().cloned().unwrap_or_default()
        }
    }

    fn app_run(pid: u32) -> User {
        User {
            pid,
            ours: false,
            app: true,
            name: "roomlerd.exe".to_string(),
            parent: Some("roomler-desktop.exe".to_string()),
        }
    }

    impl Machine for Script {
        fn now(&self) -> Duration {
            self.now.get()
        }
        fn sleep(&self, how_long: Duration) {
            self.now.set(self.now.get() + how_long);
        }
        fn log(&self, line: &str) {
            self.did(line);
        }
        fn launcher(&self) -> Option<u32> {
            (self.now() < self.launcher_until).then_some(77)
        }
        fn app_runs(&self) -> bool {
            self.app
        }
        fn stoppable(&self) -> Result<u32, String> {
            if self.disabled.is_some_and(|from| self.now() >= from) {
                return Err("the service is disabled".to_string());
            }
            self.stoppable.clone()
        }
        fn changeable(&self) -> Result<(), String> {
            self.asked_to_change.set(self.asked_to_change.get() + 1);
            if self.marked.is_some_and(|from| self.now() >= from) {
                return Err("marked for deletion".to_string());
            }
            Ok(())
        }
        fn state(&self) -> Result<State, String> {
            if let Some((at, to)) = self.settles.get()
                && self.now() >= at
            {
                self.state.set(to);
                self.settles.set(None);
                if to == State::Stopped {
                    self.stopped_at.set(Some(at));
                }
            }
            Ok(self.state.get())
        }
        /// The lists are 5 ms apart.
        fn watch(&self, how_long: Duration) {
            assert!(self.now() < S(3600), "it never ends");
            let end = self.now() + how_long;
            loop {
                let mut seen: Vec<User> = self.run_at(self.now()).into_iter().collect();
                if self.launcher_by_app && self.now() < self.launcher_until {
                    seen.push(app_run(77));
                }
                let mut runs = self.runs.borrow_mut();
                seen.retain(|user| !runs.contains(user));
                runs.extend(seen);
                if self.now() >= end {
                    break;
                }
                self.now.set(end.min(self.now() + Duration::from_millis(5)));
            }
        }
        fn runs(&self) -> Vec<User> {
            self.runs.take()
        }
        fn users(&self, host: u32) -> Result<Vec<User>, String> {
            assert_eq!(host, HOST);
            let stopped = self.stopped_at.get();
            if stopped.is_some() && self.users_fail_after_the_stop {
                return Err("no answer".to_string());
            }
            let mut users = Vec::new();
            if stopped.is_none_or(|at| self.now() < at + self.host_lingers) {
                for pid in [HOST, HOST + 1] {
                    users.push(User {
                        pid,
                        ours: true,
                        app: false,
                        name: "roomlerd.exe".to_string(),
                        parent: None,
                    });
                }
            }
            let held = self
                .holder
                .is_some_and(|(from, to)| (from..to).contains(&self.now()));
            if self.launcher_by_hand && self.now() < self.launcher_until {
                users.push(User {
                    pid: 77,
                    ours: false,
                    app: false,
                    name: "roomlerd.exe".to_string(),
                    parent: None,
                });
            }
            let looks = !self.polls || (!self.looked_at.is_zero() && self.now() >= self.blind);
            let held = held || (looks && self.visited_at(self.now()));
            let run = self.run_at(self.now());
            if held || (self.holder_after_the_stop && stopped.is_some()) {
                users.push(User {
                    pid: 99,
                    ours: false,
                    app: false,
                    name: "scan.exe".to_string(),
                    parent: None,
                });
            }
            self.watch(self.question);
            let runs = self.runs();
            users.extend(run.filter(|run| !runs.contains(run)));
            users.extend(runs);
            Ok(users)
        }
        fn stop(&self) -> Result<(), String> {
            self.did("stop");
            self.asked_to_stop.set(Some(self.now()));
            self.state.set(State::StopPending);
            self.settles
                .set(Some((self.now() + self.stop_takes, State::Stopped)));
            Ok(())
        }
        fn start(&self) -> Result<(), String> {
            if self.start_fails {
                return Err("error 1058".to_string());
            }
            self.did("start");
            self.asked_to_stop.set(None);
            self.state.set(State::StartPending);
            self.settles.set(Some((
                self.now() + Duration::from_millis(400),
                State::Running,
            )));
            Ok(())
        }
        fn remember(&self, stopped: bool) -> Result<(), String> {
            self.remembered.set(stopped);
            Ok(())
        }
    }

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn the_service_is_stopped_and_its_host_gone_before_the_look() {
        let m = Script::default();
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert_eq!(m.state(), Ok(State::Stopped));
        assert!(m.remembered.get(), "the end of the install has to know");
        assert_eq!(m.users(HOST), Ok(vec![]), "the host is gone");
        assert!(m.now() < QUIET + S(2), "{:?}", m.now());
        assert_eq!(m.asked_to_change.get(), 2, "a write, so not in every look");

        // The host says STOPPED and takes 3 s to go, with what it started.
        let m = Script {
            host_lingers: S(3),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert_eq!(m.users(HOST), Ok(vec![]), "the host is gone");
        assert!(m.now() >= QUIET + S(3), "{:?}", m.now());
    }

    /// The updater starts the watcher of its install after `msiexec`.
    #[test]
    fn nothing_is_stopped_while_the_program_that_started_the_install_runs() {
        let m = Script {
            launcher_until: S(11),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert!(m.now() >= S(11));
        assert!(
            m.now() < S(13),
            "the watch runs beside that wait: {:?}",
            m.now()
        );
        assert!(m.said().contains("nobody else"), "{}", m.said());

        // One that a person ran is no child of the service, and nobody else's either.
        let m = Script {
            launcher_until: S(11),
            launcher_by_hand: true,
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert!(m.now() < S(13), "nor is it a visitor: {:?}", m.now());

        let m = Script {
            launcher_until: S(3600),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert!(m.said().contains("still runs"), "{}", m.said());
    }

    /// #5223 — a worker of 0.4.258 left 32 s after `msiexec` on one PC that routes for its
    /// network. Given up on at 30 s, it cost that PC two looks of 103 and 109 s.
    #[test]
    fn a_worker_that_leaves_slowly_is_waited_for() {
        for leaves in [32, 45, 70] {
            let m = Script {
                launcher_until: S(leaves),
                ..Script::default()
            };
            stop_first(&m);
            assert_eq!(m.acts(), ["stop"], "gone after {leaves} s: {}", m.said());
            assert!(m.now() >= S(leaves), "never while it runs: {:?}", m.now());
            assert!(m.now() < S(leaves + 2), "{:?}", m.now());
        }

        // One that never leaves keeps the service running, and costs the wait alone: a
        // small part of the 600 s its updater gives an install (`INSTALLER_BUDGET`,
        // `post_install.rs`; `UPDATE_STOP_WINDOW`, `updater.rs`).
        let m = Script {
            launcher_until: S(3600),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert_eq!(m.state(), Ok(State::Running));
        assert!(m.now() <= LAUNCHER_BOUND + POLL, "{:?}", m.now());
        let longest = LAUNCHER_BOUND + AGAIN_BOUND + STOP_BOUND + START_BOUND;
        assert!(longest <= S(600) / 3, "{longest:?}");
    }

    #[test]
    fn a_program_that_has_a_file_of_ours_open_leaves_the_service_running() {
        let m = Script {
            holder: Some((S(0), S(3600))),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert!(
            m.said().contains("scan.exe (99, parent gone)"),
            "{}",
            m.said()
        );
        assert!(!m.remembered.get());
        assert!(
            m.now() <= LET_GO_BOUND + POLL,
            "it is not watched for longer: {:?}",
            m.now()
        );

        // A scan lets go, and costs nothing but its own time.
        let m = Script {
            holder: Some((S(0), S(3))),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert_eq!(m.state(), Ok(State::Stopped));
    }

    /// A scanner that opens our files again and again is there at the look as well.
    #[test]
    fn a_program_that_comes_and_goes_leaves_the_service_running() {
        let ms = Duration::from_millis;
        let quick = [(300, 50), (500, 200), (1000, 50), (1000, 200), (1400, 40)];
        let slow = [
            (1600, 50),
            (2000, 100),
            (2500, 100),
            (5000, 200),
            (10_000, 400),
        ];
        for (every, long) in quick.into_iter().chain(slow) {
            // Whoever first comes after the watch is not seen: nothing knows of it.
            for first in (0..every.min(QUIET.as_millis() as u64 - 50)).step_by(70) {
                for app in [false, true] {
                    let m = Script {
                        visitor: Some((ms(every), ms(long), ms(first))),
                        app,
                        ..Script::default()
                    };
                    stop_first(&m);
                    let case = format!("{long} ms every {every} ms from {first} ms: {}", m.said());
                    assert_eq!(m.acts(), [""; 0], "{case}");
                    assert!(m.said().contains("scan.exe (99, parent gone)"), "{case}");
                    let bound = match every {
                        ..1500 => ms(first) + LET_GO_BOUND + S(1),
                        _ => AGAIN_BOUND + POLL,
                    };
                    assert!(m.now() <= bound, "{case}: {:?}", m.now());
                }
            }
        }
        // Once is no rhythm: a while later it has not come back.
        let m = Script {
            holder: Some((S(1), S(2))),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert!(m.now() >= S(2) + ROUND, "{:?}", m.now());
        assert!(m.now() < S(2) + ROUND + S(2), "{:?}", m.now());
        assert!(
            m.said().contains("scan.exe (99, parent gone), visits: 1"),
            "{}",
            m.said()
        );
    }

    /// The desktop app's own runs of our program, 10 s apart: the stop and both looks
    /// go between two of them, wherever in its round the update begins or its launcher
    /// leaves, and with a poll that is a bit early or late.
    #[test]
    fn the_stop_goes_between_two_polls_of_the_desktop_app() {
        let ms = Duration::from_millis;
        for every in [9_700, 10_000, 10_500] {
            for first in (0..every).step_by(130) {
                for (long, launcher) in [(120, 0), (400, 0), (750, 0), (120, 9_300), (400, 12_000)]
                {
                    let m = Script {
                        launcher_until: ms(launcher),
                        visitor: Some((ms(every), ms(long), ms(first))),
                        polls: true,
                        app: true,
                        ..Script::default()
                    };
                    stop_first(&m);
                    let case = format!(
                        "{long} ms every {every} ms from {first} ms, the launcher {launcher} ms"
                    );
                    assert_eq!(m.acts(), ["stop"], "{case}: {}", m.said());
                    let stopped = m.stopped_at.get().unwrap() - m.stop_takes;
                    let mut at = stopped;
                    while at < stopped + S(3) {
                        assert!(
                            !m.visited_at(at),
                            "{case}: one at {at:?}, the stop at {stopped:?}"
                        );
                        at += ms(10);
                    }
                    let bound = ms(launcher) + APP_ROUND + S(4);
                    assert!(m.now() < bound, "{case}: {:?}", m.now());
                }
            }
        }
        let js = include_str!("../../roomler-desktop/src/front/app.js");
        let every = format!("setInterval(pollStatus, {})", APP_ROUND.as_millis());
        assert!(
            js.contains(&every),
            "the app polls at another rhythm than {APP_ROUND:?}"
        );
    }

    /// The looks begin as the action ends, and the second one well within this time.
    fn no_visit_at_the_looks(m: &Script, case: &str) {
        let end = m.now();
        for after in (0..500).step_by(5) {
            let at = end + Duration::from_millis(after);
            assert!(
                !m.visited_at(at),
                "{case}: {:?} at {at:?}, the action ended at {end:?}",
                m.visit_at(at)
            );
        }
    }

    /// Measured: under load a question took 0.1 s and saw one moment, so a poll of 65 ms
    /// passed between two of them. The action stopped the service after 11 s, just before
    /// the next poll, whose second run was at the second look: 100 s with it away.
    #[test]
    fn a_run_of_the_app_is_seen_however_short_it_is() {
        let ms = Duration::from_millis;
        for (long, first) in [15, 65, 160].into_iter().flat_map(|long| {
            // Between two questions, in one, and where the watch has not begun yet.
            (0..240)
                .chain(2400..2640)
                .step_by(5)
                .map(move |first| (long, first))
        }) {
            let m = Script {
                visitor: Some((S(10), ms(long), ms(first))),
                polls: true,
                app: true,
                looked_at: Duration::ZERO,
                second: ms(170),
                question: ms(100),
                stop_takes: ms(1400),
                ..Script::default()
            };
            stop_first(&m);
            let case = format!("{long} ms from {first} ms: {}", m.said());
            assert_eq!(m.acts(), ["stop"], "{case}");
            no_visit_at_the_looks(&m, &case);
            let named = "roomlerd.exe (100, parent roomler-desktop.exe), visits: 1)";
            assert!(m.said().contains(named), "{case}");
            assert!(m.now() < S(7), "right behind it: {case}: {:?}", m.now());
        }
    }

    /// The stop has the time to the app's next run. Where it takes longer, that run is
    /// waited out before the looks begin.
    #[test]
    fn a_run_that_is_due_after_a_long_stop_is_waited_out() {
        let ms = Duration::from_millis;
        // The stop itself is long, or its processes take their time to go.
        let long_stop = (500..25_000).step_by(330).map(|takes| (takes, 300));
        let long_end = (500..25_000).step_by(490).map(|lingers| (700, lingers));
        for (takes, lingers) in long_stop.chain(long_end) {
            for first in (0..10_000).step_by(490) {
                for (every, long, second) in
                    [(10_000, 50, 170), (10_600, 65, 170), (10_000, 400, 800)]
                {
                    let m = Script {
                        visitor: Some((ms(every), ms(long), ms(first))),
                        polls: true,
                        app: true,
                        second: ms(second),
                        question: ms(100),
                        stop_takes: ms(takes),
                        host_lingers: ms(lingers),
                        ..Script::default()
                    };
                    stop_first(&m);
                    let case = format!(
                        "{long} ms every {every} ms from {first} ms, the stop {takes} and {lingers} ms: {}",
                        m.said()
                    );
                    assert_eq!(m.acts(), ["stop"], "{case}");
                    no_visit_at_the_looks(&m, &case);
                    let gone = m.stopped_at.get().unwrap() + m.host_lingers;
                    let bound = LOOKS + LATE.max(ms(long + second)) + SECOND_RUN + ms(500);
                    assert!(m.now() <= gone + bound, "{case}: {:?}", m.now());
                }
            }
        }
        // The app is closed before the run that is due: nobody waits for it for long.
        for closed_at in [S(3), S(9)] {
            let m = Script {
                visitor: Some((S(10), ms(65), S(1))),
                closed_at,
                polls: true,
                app: true,
                stop_takes: S(7),
                ..Script::default()
            };
            stop_first(&m);
            assert_eq!(m.acts(), ["stop"], "it goes on: {}", m.said());
            let due = S(1) + APP_ROUND;
            assert!(m.now() >= due + LATE, "{:?}", m.now());
            assert!(m.now() < due + LATE + ms(200), "{:?}", m.now());
        }

        // Somebody else for a moment, and that run 2 s after him: neither stays for 2 s.
        let m = Script {
            visitor: Some((S(10), ms(400), S(1))),
            holder: Some((ms(9300), ms(9400))),
            polls: true,
            app: true,
            second: ms(800),
            stop_takes: ms(5900),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"], "{}", m.said());
        assert!(m.now() > ms(12_200), "the run is waited out: {:?}", m.now());

        // Many of them, all through the stop: one is always due, and that has an end.
        let m = Script {
            visitor: Some((ms(1700), ms(100), ms(4000))),
            polls: true,
            stop_takes: S(12),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        let gone = m.stopped_at.get().unwrap() + m.host_lingers;
        assert!(m.now() >= gone + LOOKS + LATE, "{:?}", m.now());
        assert!(m.now() < gone + LOOKS + LATE + S(1), "{:?}", m.now());
    }

    /// Between the app's two runs nobody is at our files. On a very busy PC that can be
    /// longer than a question, and there the app's clock is late too.
    #[test]
    fn the_second_run_of_the_app_is_waited_for() {
        let ms = Duration::from_millis;
        for gap in [0, 16, 150, 400, 800] {
            for first in (0..10_000).step_by(90) {
                for (every, takes, lingers) in [
                    (10_000, 7000, 300),
                    (10_600, 5000, 300),
                    (10_600, 7000, 300),
                    (10_900, 11_000, 300),
                    (10_600, 700, 9000),
                ] {
                    let m = Script {
                        visitor: Some((ms(every), ms(65), ms(first))),
                        polls: true,
                        app: true,
                        second: ms(170),
                        gap: ms(gap),
                        question: ms(100),
                        stop_takes: ms(takes),
                        host_lingers: ms(lingers),
                        ..Script::default()
                    };
                    stop_first(&m);
                    let case = format!(
                        "{gap} ms between, every {every} from {first} ms, the stop {takes} and {lingers} ms: {}",
                        m.said()
                    );
                    assert_eq!(m.acts(), ["stop"], "{case}");
                    no_visit_at_the_looks(&m, &case);
                    let gone = m.stopped_at.get().unwrap() + m.host_lingers;
                    assert!(m.now() <= gone + S(5), "{case}: {:?}", m.now());
                }
            }
        }
    }

    /// The app polls from the tray too, so one that is not seen in a round was missed.
    #[test]
    fn an_app_that_was_not_seen_in_a_round_is_watched_for_another() {
        let ms = Duration::from_millis;
        let m = Script {
            visitor: Some((S(10), ms(65), S(3))),
            polls: true,
            app: true,
            second: ms(170),
            blind: S(8),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert!(
            m.now() > S(13) && m.now() < S(17),
            "behind the second: {:?}",
            m.now()
        );
        assert!(m.said().contains("visits: 1)"), "{}", m.said());

        // One that asks nothing at all.
        let m = Script {
            app: true,
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert!(
            m.now() >= ROUND * 2 && m.now() < AGAIN_BOUND,
            "{:?}",
            m.now()
        );
        assert!(
            m.said().contains("nobody else, and the desktop app runs"),
            "{}",
            m.said()
        );
    }

    /// Where a person starts the update in the app, the program that started this install
    /// is a run of the app's as well. It tells nothing about the next poll.
    #[test]
    fn the_program_that_started_the_install_is_no_poll_of_the_app() {
        let ms = Duration::from_millis;
        for leaves in [500, 2500, 5000] {
            for first in (0..10_000).step_by(230) {
                let m = Script {
                    launcher_until: ms(leaves),
                    launcher_by_app: true,
                    visitor: Some((S(10), ms(65), ms(first))),
                    polls: true,
                    app: true,
                    second: ms(170),
                    ..Script::default()
                };
                stop_first(&m);
                let case = format!("poll at {first} ms, it leaves at {leaves} ms: {}", m.said());
                assert_eq!(m.acts(), ["stop"], "{case}");
                assert!(!m.said().contains("(77,"), "{case}");
                assert!(
                    m.said().contains("(100, parent roomler-desktop.exe)"),
                    "{case}"
                );
                no_visit_at_the_looks(&m, &case);
            }
        }
    }

    /// The question is old by the time the service has stopped.
    #[test]
    fn a_program_that_came_during_the_stop_has_the_service_started_again() {
        let m = Script {
            holder_after_the_stop: true,
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop", "start"]);
        assert_eq!(m.state(), Ok(State::Running));
        assert!(!m.remembered.get(), "the end has nothing to bring back");
        assert!(
            m.said().contains("scan.exe (99, parent gone)"),
            "{}",
            m.said()
        );
        assert!(
            m.now() < QUIET + CAME_BOUND + S(2),
            "away for as short as that takes: {:?}",
            m.now()
        );

        let m = Script {
            users_fail_after_the_stop: true,
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop", "start"], "no answer is no all-clear");

        // Where even that start fails, the end of the install tries again.
        let m = Script {
            holder_after_the_stop: true,
            start_fails: true,
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.state(), Ok(State::Stopped));
        assert!(m.remembered.get());
    }

    #[test]
    fn a_service_this_install_may_not_stop_is_left_alone() {
        let m = Script {
            stoppable: Err("no right to stop the service (error 5)".to_string()),
            launcher_until: S(3600),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert_eq!(m.now(), Duration::ZERO, "and nothing waits for it");
        assert!(m.said().contains("error 5"), "{}", m.said());

        // A disabled service would not start again, and one marked for deletion goes
        // with its stop: from before the install, or since a moment in the watch.
        for (from, waited) in [(S(0), S(0)), (S(2), S(4))] {
            for (disabled, marked) in [(Some(from), None), (None, Some(from))] {
                let m = Script {
                    disabled,
                    marked,
                    ..Script::default()
                };
                stop_first(&m);
                assert_eq!(m.acts(), [""; 0], "from {from:?}: {}", m.said());
                assert_eq!(m.state(), Ok(State::Running));
                assert!(!m.remembered.get());
                assert!(m.now() <= waited, "from {from:?}: {:?}", m.now());
            }
        }
    }

    #[test]
    fn a_host_that_does_not_stop_is_left_to_the_step_after_it() {
        let m = Script {
            stop_takes: S(50),
            ..Script::default()
        };
        stop_first(&m);
        assert!(m.said().contains("did not stop within 42 s"));
        assert!(m.remembered.get(), "it still stops, and has to come back");
        // The install ends there: the start waits for the stop to be over.
        start_again(&m);
        assert_eq!(m.acts(), ["stop", "start"]);
        assert_eq!(m.state(), Ok(State::Running));
    }

    /// STOPPED, and its process stays: the device is not kept offline for it.
    #[test]
    fn a_host_that_never_goes_has_the_service_started_again() {
        let m = Script {
            host_lingers: S(3600),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop", "start"]);
        assert_eq!(m.state(), Ok(State::Running));
        assert!(!m.remembered.get(), "the end has nothing to bring back");
        assert!(m.said().contains("roomlerd.exe (10, "), "{}", m.said());
        let bound = QUIET + STOP_BOUND + CAME_BOUND;
        assert!(m.now() >= bound, "{:?}", m.now());
        assert!(m.now() < bound + S(1), "{:?}", m.now());
    }

    #[test]
    fn at_the_end_only_a_service_that_is_down_is_started() {
        let m = Script {
            state: Cell::new(State::Stopped),
            ..Script::default()
        };
        start_again(&m);
        assert_eq!(m.acts(), ["start"]);
        assert_eq!(m.state(), Ok(State::Running));

        // The rollback started it.
        let m = Script::default();
        start_again(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert!(m.said().contains("runs already"));

        let m = Script {
            state: Cell::new(State::Stopped),
            start_fails: true,
            ..Script::default()
        };
        start_again(&m);
        assert!(m.said().contains("error 1058"), "{}", m.said());
    }

    /// The package runs the stop before both looks, never in the removal of the
    /// old product or in an uninstall, and the start on both ways out. None of them
    /// can fail an install.
    #[test]
    fn the_package_stops_first_and_starts_on_every_way_out() {
        let wxs = include_str!("../../roomlerd/wix-perMachine/main.wxs");
        let words = wxs.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut want = vec![
            format!(
                "<CustomAction Id='{STOP_ACTION}' BinaryKey='RoomlerMsiCa' DllEntry='StopServiceFirst' Execute='immediate' Return='ignore' />"
            ),
            format!(
                r#"<Custom Action='{STOP_ACTION}' Before='InstallValidate'> (WIX_UPGRADE_DETECTED OR Installed) AND NOT UPGRADINGPRODUCTCODE AND NOT (REMOVE="ALL") </Custom>"#
            ),
        ];
        for (action, exit) in BACK_ACTIONS {
            want.push(format!(
                "<CustomAction Id='{action}' BinaryKey='RoomlerMsiCa' DllEntry='StartServiceAgain' Execute='immediate' Return='ignore' />"
            ));
            want.push(format!(
                "<Custom Action='{action}' OnExit='{exit}'> {STOPPED_PROPERTY} </Custom>"
            ));
        }
        for want in want {
            assert_eq!(words.matches(&want).count(), 1, "{want}");
        }
        assert_ne!(STOPPED_PROPERTY, STOPPED_PROPERTY.to_uppercase());
    }
}
