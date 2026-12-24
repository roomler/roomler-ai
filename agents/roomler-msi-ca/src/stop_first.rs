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
/// gone. The updater starts the watcher of its install only after `msiexec`: up to
/// 5.3 s later, and the worker it runs in was gone after 11 s (one PC, seven
/// updates). A stop before that could end the worker first, and nobody would watch
/// the install.
pub const LAUNCHER_BOUND: Duration = Duration::from_secs(30);
/// How long another program may keep a file of ours open before the action leaves
/// the service running. Nothing is offline meanwhile.
pub const LET_GO_BOUND: Duration = Duration::from_secs(5);
/// From the stop to the end of the service's host: what the step that stops the
/// service gives it (`STOP_WAIT_BOUND`, `win_service/lifecycle.rs`).
pub const STOP_BOUND: Duration = Duration::from_secs(35);
/// The same as [`LET_GO_BOUND`] once the service is down, so it is shorter.
pub const CAME_BOUND: Duration = Duration::from_secs(2);
/// How long a start waits for RUNNING.
pub const START_BOUND: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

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
    /// The service's host, or a program of ours that descends from it.
    pub ours: bool,
    pub name: String,
}

pub trait Machine {
    fn now(&self) -> Duration;
    fn sleep(&self, how_long: Duration);
    fn log(&self, line: &str);
    /// The program of ours that started this install's `msiexec`, while it runs.
    fn launcher(&self) -> Option<u32>;
    /// The pid of the service's host, where the service runs, may be stopped by
    /// this install and could be started again. Otherwise the reason.
    fn stoppable(&self) -> Result<u32, String>;
    fn state(&self) -> Result<State, String>;
    /// Every process that has a file of ours open.
    fn users(&self, host: u32) -> Result<Vec<User>, String>;
    fn stop(&self) -> Result<(), String>;
    fn start(&self) -> Result<(), String>;
    /// Keep [`STOPPED_PROPERTY`] for the end of the install.
    fn remember(&self, stopped: bool) -> Result<(), String>;
}

fn names<'a>(users: impl Iterator<Item = &'a User>) -> String {
    users
        .map(|u| format!("{} ({})", u.name, u.pid))
        .collect::<Vec<_>>()
        .join(", ")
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

fn stop(m: &impl Machine) -> Result<String, String> {
    m.stoppable()?;
    let began = m.now();
    while let Some(pid) = m.launcher() {
        if m.now() - began >= LAUNCHER_BOUND {
            return Err(format!(
                "the program of ours that started this install ({pid}) still runs"
            ));
        }
        m.sleep(POLL);
    }
    let waited = m.now() - began;
    let host = m.stoppable()?;
    let began = m.now();
    loop {
        let users = m.users(host)?;
        if users.iter().all(|u| u.ours) {
            if users.is_empty() {
                return Err("no file of ours is in use".to_string());
            }
            break;
        }
        if m.now() - began >= LET_GO_BOUND {
            return Err(format!(
                "another program has a file of ours open, so Windows Installer looks for it either way: {}",
                names(users.iter().filter(|u| !u.ours))
            ));
        }
        m.sleep(POLL);
    }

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
        m.sleep(POLL);
    }
    let stopped = m.now();
    // STOPPED is not enough: the host and what it started have our files open until
    // they are gone, a moment later. Whoever else is there now came since the question
    // above, or is a program of ours the service does not end.
    let mut others_since = None;
    loop {
        let users = match m.users(host) {
            Ok(users) if users.is_empty() => {
                return Ok(format!(
                    "the service is stopped, {:.1} s after it was asked to, its processes were gone {:.1} s later, and nobody has a file of ours open ({:.1} s waited before for the program that started this install)",
                    (stopped - began).as_secs_f32(),
                    (m.now() - stopped).as_secs_f32(),
                    waited.as_secs_f32()
                ));
            }
            Ok(users) => users,
            Err(why) => return Err(back_at_once(m, &why)),
        };
        let now = m.now();
        if users.iter().any(|u| u.pid == host) && now - began < STOP_BOUND {
            others_since = None;
        } else if now - *others_since.get_or_insert(now) >= CAME_BOUND {
            let why = format!("a file of ours is open: {}", names(users.iter()));
            return Err(back_at_once(m, &why));
        }
        m.sleep(POLL);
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
        /// From the stop on, however long it took to come to it.
        holder_after_the_stop: bool,
        stoppable: Result<u32, String>,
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
                holder_after_the_stop: false,
                stoppable: Ok(HOST),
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
        fn said(&self) -> String {
            self.did.borrow().last().cloned().unwrap_or_default()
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
        fn stoppable(&self) -> Result<u32, String> {
            self.stoppable.clone()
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
                        name: "roomlerd.exe".to_string(),
                    });
                }
            }
            let held = self
                .holder
                .is_some_and(|(from, to)| (from..to).contains(&self.now()));
            if held || (self.holder_after_the_stop && stopped.is_some()) {
                users.push(User {
                    pid: 99,
                    ours: false,
                    name: "scan.exe".to_string(),
                });
            }
            Ok(users)
        }
        fn stop(&self) -> Result<(), String> {
            self.did("stop");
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
        assert!(m.now() < S(2), "{:?}", m.now());

        // The host says STOPPED and takes 3 s to go, with what it started.
        let m = Script {
            host_lingers: S(3),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert_eq!(m.users(HOST), Ok(vec![]), "the host is gone");
        assert!(m.now() >= S(3), "{:?}", m.now());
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

        let m = Script {
            launcher_until: S(3600),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert!(m.said().contains("still runs"), "{}", m.said());
    }

    #[test]
    fn a_program_that_has_a_file_of_ours_open_leaves_the_service_running() {
        let m = Script {
            holder: Some((S(0), S(3600))),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), [""; 0]);
        assert!(m.said().contains("scan.exe (99)"), "{}", m.said());
        assert!(!m.remembered.get());
        assert!(m.now() <= LET_GO_BOUND + POLL);

        // A scan lets go, and costs nothing but its own time.
        let m = Script {
            holder: Some((S(0), S(3))),
            ..Script::default()
        };
        stop_first(&m);
        assert_eq!(m.acts(), ["stop"]);
        assert_eq!(m.state(), Ok(State::Stopped));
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
        assert!(m.said().contains("scan.exe (99)"), "{}", m.said());
        assert!(
            m.now() < CAME_BOUND + S(2),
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
    }

    #[test]
    fn a_host_that_does_not_stop_is_left_to_the_step_after_it() {
        let m = Script {
            stop_takes: S(50),
            ..Script::default()
        };
        stop_first(&m);
        assert!(m.said().contains("did not stop within 35 s"));
        assert!(m.remembered.get(), "it still stops, and has to come back");
        // The install ends there: the start waits for the stop to be over.
        start_again(&m);
        assert_eq!(m.acts(), ["stop", "start"]);
        assert_eq!(m.state(), Ok(State::Running));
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
