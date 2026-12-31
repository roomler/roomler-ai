// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5367, #5355 — the per-user package looks before it changes anything.
//!
//! An update of an account without administrator rights that fails once the old version is
//! being removed cannot be taken back whole: the files come back, the registration does
//! not, and Windows lists no Roomler for that person any more. So what is known to end the
//! run is asked first, while the old version is still registered: whether another program
//! holds a file that the copy replaces, and does not share its deletion. [`aside`] sees to
//! our own programs, which can be renamed while they run. Such a file cannot.
//!
//! - It waits [`LET_GO`] for the file, and with windows on the screen it asks the person,
//!   by name. A run that asks nobody ends there, as cancelled (1602) and not as failed:
//!   1603 twice would have the updater leave the release alone.
//! - A run WITH administrator rights is not stopped: Windows Installer leaves the new file
//!   to the next start of Windows there, and the run ends 3010.
//! - Where the updater started the run, its daemon leaves a moment later. With Restart
//!   Manager off for the package (#5355) Windows Installer goes through every module of
//!   every process where a file of ours is open, for minutes on a busy PC (#5196). So the
//!   look waits for that daemon first.
//!
//! [`aside`]: crate::aside

use std::time::Duration;

/// The property that names the files somebody holds. Where it is set, the next action
/// ends the run.
pub const HELD_PROPERTY: &str = "RoomlerHeldFiles";
/// Set where our program is here ([`crate::aside::is_here`]) and Windows Installer has no
/// record of it: what an update leaves that failed (#5367), or whose installer was killed.
/// The daemon that runs from it has to be stopped as in an update.
pub const UNLISTED_PROPERTY: &str = "RoomlerUnlisted";

/// How long the program of ours that started the run is waited for: as in
/// [`crate::stop_first`].
pub const LAUNCHER_BOUND: Duration = crate::stop_first::LAUNCHER_BOUND;
/// How long another program has to let go of a file, each time it is asked for.
pub const LET_GO: Duration = Duration::from_secs(10);
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// A file that the copy replaces and somebody holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub file: String,
    /// The programs that have it open, as far as Windows tells.
    pub by: Vec<String>,
}

/// What the person says to the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Again,
    /// Also where nobody is asked.
    GiveUp,
}

pub trait Place {
    fn now(&self) -> Duration;
    fn sleep(&self, how_long: Duration);
    fn log(&self, line: &str);
    /// Whether the program of ours that started this run still runs.
    fn launcher(&self) -> bool;
    /// Whether this run can leave a file to the next start of Windows.
    fn can_leave_it(&self) -> bool;
    /// The files that the copy replaces and somebody holds, just now.
    fn held(&self) -> Vec<Held>;
    fn ask(&self, question: &str) -> Answer;
}

/// The files that end this run, or none where it goes on.
pub fn look(m: &impl Place) -> Vec<Held> {
    let began = m.now();
    while m.launcher() {
        if m.now().saturating_sub(began) >= LAUNCHER_BOUND {
            m.log("look: the program of ours that started this run does not end; it goes on");
            break;
        }
        m.sleep(LOOK_EVERY);
    }
    if m.can_leave_it() {
        return Vec::new();
    }
    loop {
        let asked = m.now();
        let held = loop {
            let held = m.held();
            if held.is_empty() {
                m.log("look: no other program is in the way of a file");
                return held;
            }
            if m.now().saturating_sub(asked) >= LET_GO {
                break held;
            }
            m.sleep(LOOK_EVERY);
        };
        m.log(&format!("look: {}", words(&held)));
        if m.ask(&question(&held)) == Answer::GiveUp {
            m.log("look: nothing was changed, and the installed version stays as it is");
            return held;
        }
    }
}

/// `roomlerd.exe is open in backup.exe`, for the log and the question.
fn words(held: &[Held]) -> String {
    let one = |held: &Held| {
        let by = match &held.by[..] {
            [] => "another program".to_string(),
            by => by.join(", "),
        };
        format!("{} is open in {by}", held.file)
    };
    held.iter().map(one).collect::<Vec<_>>().join("; ")
}

fn question(held: &[Held]) -> String {
    format!(
        "Roomler cannot be updated yet: {}. Close that program and choose Retry. \
         With Cancel nothing changes, and the installed version stays.",
        words(held)
    )
}

/// The names for [`HELD_PROPERTY`].
pub fn names(held: &[Held]) -> String {
    let names = held.iter().map(|held| held.file.as_str());
    names.collect::<Vec<_>>().join(", ")
}

/// Whether the copy replaces a file that is there, by Windows Installer's rule for a
/// package whose files are not newer than their versions say: `there` and `new` are the
/// versions of the two (`None` for a file that has none), `same` is whether two files
/// without a version have one content.
pub fn replaces(there: Option<&str>, new: Option<&str>, same: bool) -> bool {
    match (there, new) {
        (Some(there), Some(new)) => numbers(there) < numbers(new),
        (None, Some(_)) => true,
        // A file with a version stays where the new one has none.
        (Some(_), None) => false,
        (None, None) => !same,
    }
}

/// Four numbers, as Windows compares them; what is no number counts as 0.
pub fn numbers(version: &str) -> [u32; 4] {
    let mut numbers = [0; 4];
    for (number, text) in numbers.iter_mut().zip(version.trim().split('.')) {
        *number = text.parse().unwrap_or(0);
    }
    numbers
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// A run of the installer on a clock of its own.
    struct Run {
        clock: Cell<Duration>,
        launcher_ends: Duration,
        administrator: bool,
        /// From when to when another program holds roomlerd.exe.
        held: Option<(Duration, Duration)>,
        /// What the person says, one after the other; then nobody is there.
        says: RefCell<Vec<Answer>>,
        asked: RefCell<Vec<String>>,
        looks: Cell<u32>,
        said: RefCell<Vec<String>>,
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn a_run() -> Run {
        Run {
            clock: Cell::default(),
            launcher_ends: Duration::ZERO,
            administrator: false,
            held: None,
            says: RefCell::default(),
            asked: RefCell::default(),
            looks: Cell::default(),
            said: RefCell::default(),
        }
    }

    impl Place for Run {
        fn now(&self) -> Duration {
            self.clock.get()
        }
        fn sleep(&self, how_long: Duration) {
            self.clock.set(self.clock.get() + how_long);
        }
        fn log(&self, line: &str) {
            self.said.borrow_mut().push(line.to_string());
        }
        fn launcher(&self) -> bool {
            self.now() < self.launcher_ends
        }
        fn can_leave_it(&self) -> bool {
            self.administrator
        }
        fn held(&self) -> Vec<Held> {
            self.looks.set(self.looks.get() + 1);
            let held = self
                .held
                .is_some_and(|(from, to)| (from..to).contains(&self.now()));
            let one = || Held {
                file: "roomlerd.exe".into(),
                by: vec!["backup.exe".into()],
            };
            held.then(one).into_iter().collect()
        }
        fn ask(&self, question: &str) -> Answer {
            self.asked.borrow_mut().push(question.to_string());
            let mut says = self.says.borrow_mut();
            if says.is_empty() {
                return Answer::GiveUp;
            }
            // Somebody took a minute over it.
            self.sleep(secs(60));
            says.remove(0)
        }
    }

    #[test]
    fn nothing_held_costs_one_look_and_no_wait() {
        let run = a_run();
        assert_eq!(look(&run), []);
        assert_eq!((run.looks.get(), run.now()), (1, Duration::ZERO));
    }

    #[test]
    fn a_short_hold_is_waited_out() {
        let run = Run {
            held: Some((Duration::ZERO, secs(4))),
            ..a_run()
        };
        assert_eq!(look(&run), []);
        assert!(run.asked.borrow().is_empty());
        assert!(run.now() <= secs(5), "{:?}", run.now());
    }

    /// Nobody to ask: the run ends before it has changed anything, and says who it was.
    #[test]
    fn a_long_hold_ends_the_run() {
        let run = Run {
            held: Some((Duration::ZERO, secs(9999))),
            ..a_run()
        };
        let held = look(&run);
        assert_eq!(names(&held), "roomlerd.exe");
        assert!(run.now() <= LET_GO + LOOK_EVERY, "{:?}", run.now());
        let said = run.said.borrow().join("\n");
        assert!(
            said.contains("roomlerd.exe is open in backup.exe"),
            "{said}"
        );
        assert!(said.contains("nothing was changed"), "{said}");
    }

    #[test]
    fn a_person_who_closes_the_program_goes_on() {
        let run = Run {
            held: Some((Duration::ZERO, secs(30))),
            says: RefCell::new(vec![Answer::Again]),
            ..a_run()
        };
        assert_eq!(look(&run), []);
        let asked = run.asked.borrow();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].contains("roomlerd.exe is open in backup.exe"));
        assert!(asked[0].contains("Retry") && asked[0].contains("Cancel"));
    }

    #[test]
    fn a_person_who_gives_up_ends_it() {
        let run = Run {
            held: Some((Duration::ZERO, secs(9999))),
            says: RefCell::new(vec![Answer::Again, Answer::GiveUp]),
            ..a_run()
        };
        assert_eq!(names(&look(&run)), "roomlerd.exe");
        assert_eq!(run.asked.borrow().len(), 2);
    }

    /// With administrator rights the file waits for the next start of Windows.
    #[test]
    fn an_administrators_run_is_not_stopped() {
        let run = Run {
            held: Some((Duration::ZERO, secs(9999))),
            administrator: true,
            ..a_run()
        };
        assert_eq!(look(&run), []);
        assert_eq!(run.looks.get(), 0);
    }

    /// The updater's daemon has to be gone before Windows Installer looks, and one that
    /// never goes does not stop the run.
    #[test]
    fn the_updaters_daemon_is_waited_for() {
        for (administrator, ends, takes) in [
            (false, secs(3), secs(3)),
            (true, secs(3), secs(3)),
            (false, secs(9999), LAUNCHER_BOUND),
        ] {
            let run = Run {
                launcher_ends: ends,
                administrator,
                ..a_run()
            };
            assert_eq!(look(&run), []);
            assert_eq!(run.now(), takes);
        }
    }

    #[test]
    fn a_file_is_replaced_by_windows_installers_rule() {
        let v = |of: &'static str| Some(of);
        for (there, new, same, want) in [
            (v("0.4.9501.0"), v("0.4.9502.0"), false, true),
            (v("0.4.9502.0"), v("0.4.9502.0"), false, false),
            (v("0.4.9999.0"), v("0.4.10000.0"), false, true),
            (v("14.50.35719.0"), v("14.44.35211.0"), false, false),
            (v("0.4.9502"), v("0.4.9502.0"), false, false),
            (None, v("0.4.9502.0"), false, true),
            (v("1.0"), None, false, false),
            (None, None, true, false),
            (None, None, false, true),
        ] {
            assert_eq!(replaces(there, new, same), want, "{there:?} {new:?} {same}");
        }
    }

    #[test]
    fn a_program_that_windows_does_not_name_is_another_program() {
        let held = [Held {
            file: "README.txt".into(),
            by: Vec::new(),
        }];
        assert_eq!(words(&held), "README.txt is open in another program");
    }
}
