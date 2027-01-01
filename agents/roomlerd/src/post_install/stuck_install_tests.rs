// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5379, #5196 — one test for each way through the recovery, on a scripted computer
//! with a virtual clock, and beside them the way it was before ([`as_before`]), which
//! fails each of the faults.

use super::super::{InstallStatus, ServiceHandle, ServiceLook, ServiceVerdict, settle_service};
use super::*;
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

const LIMITS: Limits = Limits::OF_AN_UPDATE;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn mins(n: u64) -> Duration {
    secs(n * 60)
}

/// Where our first try stands once its client is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Works {
    /// Windows comes to an end by itself at that time, with the version registered or
    /// with the install taken back. Meanwhile it goes from step to step.
    Until(Duration, bool),
    /// A step ends by itself at the first time, and Windows, with no step then, comes to
    /// its end at the second.
    StepThenNone(Duration, Duration),
    /// A library step hangs. Ended, it counts as done.
    HangsInALibrary,
    /// A library step ends by itself in the moment in which it is to be ended.
    GoesAtItsEnd,
    /// A program hangs. Ended, the install is taken back.
    HangsInAProgram,
    /// A program hangs, and the helper of the library steps stands beside it, idle. The
    /// program's end counts as done, and the helper has the step after it, which goes
    /// through or hangs too.
    HangsInAProgramByTheHelper { then_hangs: bool },
    /// So many programs hang, one after the other. Each that is ended counts as done.
    ProgramsInTurn(u32),
    /// Windows Installer's own process hangs, with no step.
    HangsItself,
    /// It hangs, with a step that hangs as well.
    HangsItselfAndInAStep,
    /// One and the same library step is at work until that time, and then Windows comes to
    /// its end as with `Until`. Ended, it counts as done.
    StepWorksUntil(Duration, bool),
    /// Windows Installer's own process is at work until that time, and comes to its end
    /// then. The helper of the library steps is there all the time and idle.
    ItselfWorksUntil(Duration, bool),
}

/// For ever, for this clock.
const NEVER: Duration = Duration::from_secs(600 * 60);

/// One more run of the package.
#[derive(Debug, Clone)]
struct Try {
    starts: Result<(), String>,
    code: i32,
    takes: Duration,
}

impl Try {
    fn goes_through() -> Self {
        Self {
            starts: Ok(()),
            code: 0,
            takes: secs(40),
        }
    }
}

/// A computer in the middle of our update.
struct Pc {
    now: Duration,
    /// From when on our service runs, or does not.
    service: Vec<(Duration, bool)>,
    /// When the first try's client ends by itself.
    first_over: Option<(Duration, i32)>,
    first_runs: bool,
    works: Works,
    /// When the service is through with our first try, once that is known.
    done_at: Option<Duration>,
    /// What is registered once it is.
    registered: bool,
    /// Another program's installs, from and to.
    others: Vec<(Duration, Duration)>,
    /// A `msiexec` that somebody starts while the service is at work on ours: it holds
    /// the lock for three seconds and ends with 1618.
    passes: Vec<Duration>,
    /// Another program's installer stands open at its first window, and is of use.
    open: bool,
    /// An install of another program was ended at its work.
    broke_theirs: bool,
    /// So many times somebody starts a `msiexec` right after the steps were read, and so
    /// at the last look at the lock before the service's process is ended.
    passers: u32,
    /// The steps were read, and nothing was asked since.
    steps_read: bool,
    /// How long a process that is told to end takes to go. `None`: it goes at once.
    slow: Option<Duration>,
    /// The same for our client.
    slow_client: Option<Duration>,
    /// A run can be asked for every step.
    repeats: bool,
    /// This process may end nothing.
    no_rights: bool,
    /// The idle helper of `ItselfWorksUntil` is there.
    helper: bool,
    tries: VecDeque<Try>,
    /// The try that runs, and until when.
    run: Option<(Duration, i32)>,
    /// What was done, with its second.
    did: Vec<(u64, String)>,
}

impl Pc {
    /// Ten minutes in, with our service away, and an installer of another program open.
    fn stuck(works: Works) -> Self {
        Self {
            now: Duration::ZERO,
            service: vec![(Duration::ZERO, true), (secs(20), false)],
            first_over: None,
            first_runs: true,
            works,
            done_at: None,
            registered: false,
            others: Vec::new(),
            passes: Vec::new(),
            open: true,
            broke_theirs: false,
            passers: 0,
            steps_read: false,
            slow: None,
            slow_client: None,
            repeats: true,
            no_rights: false,
            helper: true,
            tries: VecDeque::new(),
            run: None,
            did: Vec::new(),
        }
    }

    fn act(&mut self, what: impl Into<String>) {
        self.did.push((self.now.as_secs(), what.into()));
    }

    fn acts(&self) -> Vec<&str> {
        self.did.iter().map(|(_, what)| what.as_str()).collect()
    }

    fn at(&self, what: &str) -> u64 {
        let found = self.did.iter().find(|(_, did)| did.starts_with(what));
        found
            .unwrap_or_else(|| panic!("no {what} in {:?}", self.did))
            .0
    }

    /// Whether the service still has our first try.
    fn has_ours(&self) -> bool {
        match (self.done_at, self.works) {
            (Some(at), _) => self.now < at,
            (
                None,
                Works::Until(at, _)
                | Works::StepThenNone(_, at)
                | Works::StepWorksUntil(at, _)
                | Works::ItselfWorksUntil(at, _),
            ) => self.now < at,
            (None, _) => true,
        }
    }

    fn step(&self, pid: u32, created: u64, name: &str) -> Process {
        Process {
            pid,
            created,
            name: name.to_string(),
            age: self.now.saturating_sub(secs(created)),
            line: Some(String::new()),
            // What its start took.
            did: vec![did(pid, created, secs(2), 5 << 20)],
        }
    }

    /// The same, and it keeps a core busy.
    fn at_work(&self, pid: u32, created: u64, name: &str) -> Process {
        Process {
            did: vec![did(pid, created, self.now, 5 << 20)],
            ..self.step(pid, created, name)
        }
    }

    /// A process is told to end: how long it is still there once this has waited for it.
    fn told(&mut self, slow: Option<Duration>) -> (End, Duration) {
        let Some(goes_after) = slow else {
            return (End::Ended, Duration::ZERO);
        };
        self.now += ENDS_WITHIN;
        (End::Told, goes_after.saturating_sub(ENDS_WITHIN))
    }

    fn end_ours(&mut self, more: Duration, registered: bool) {
        self.done_at = Some(self.now + more);
        self.registered = registered;
    }

    /// Every `msiexec.exe`, whoever it is.
    fn end_every_installer(&mut self) {
        self.act("end every installer");
        self.open = false;
        let now = self.now;
        if self
            .others
            .iter()
            .any(|(from, to)| (*from..*to).contains(&now))
        {
            self.broke_theirs = true;
            self.others.clear();
        }
        if self.has_ours() {
            self.end_ours(Duration::ZERO, false);
        }
    }

    /// The package is in, and nobody else was hurt.
    fn all_is_well(&self, recovered: &Recovered) -> bool {
        let installed = match &recovered.came {
            Came::ThroughAlone => self.registered,
            Came::To(Run::Over(Some(0))) => true,
            _ => false,
        };
        installed && self.open && !self.broke_theirs
    }
}

impl InstallHost for Pc {
    fn awake(&mut self) -> Duration {
        self.steps_read = false;
        self.now
    }

    fn pause(&mut self, how_long: Duration) {
        self.now += how_long;
    }

    fn service_runs(&mut self) -> bool {
        let now = self.now;
        let last = self.service.iter().rev().find(|(from, _)| *from <= now);
        last.is_some_and(|(_, runs)| *runs)
    }

    fn run(&mut self, wait: Duration) -> Run {
        let over = match self.run {
            Some(run) => Some(run),
            None if self.first_runs => self.first_over,
            None => return Run::Over(Some(1)),
        };
        match over {
            Some((at, code)) if at <= self.now + wait => {
                self.now = self.now.max(at);
                Run::Over(Some(code))
            }
            _ => {
                self.now += wait;
                Run::AtWork
            }
        }
    }

    fn lock(&mut self) -> Lock {
        let now = self.now;
        let passes = |from: &Duration| (*from..*from + secs(3)).contains(&now);
        let first_is_over = self.first_over.is_some_and(|(at, _)| at <= now);
        if self.first_runs && !first_is_over && self.run.is_none() {
            Lock::Held
        } else if self.has_ours() {
            let passes_now = std::mem::take(&mut self.steps_read) && self.passers > 0;
            self.passers -= u32::from(passes_now);
            if passes_now || self.passes.iter().any(passes) {
                Lock::Held
            } else {
                Lock::Left
            }
        } else if self
            .others
            .iter()
            .any(|(from, to)| (*from..*to).contains(&now))
        {
            Lock::Held
        } else {
            Lock::Gone
        }
    }

    fn end_client(&mut self) -> End {
        if self.no_rights {
            return End::Not("error 5".to_string());
        }
        self.act("end our client");
        let (end, still) = self.told(self.slow_client);
        self.first_runs = end == End::Told;
        if self.first_runs {
            self.first_over = Some((self.now + still, 1));
        }
        match self.works {
            Works::Until(at, registered)
            | Works::StepWorksUntil(at, registered)
            | Works::ItselfWorksUntil(at, registered) => {
                (self.done_at, self.registered) = (Some(at), registered)
            }
            Works::StepThenNone(_, at) => (self.done_at, self.registered) = (Some(at), true),
            _ => {}
        }
        end
    }

    fn steps(&mut self) -> Result<Vec<Process>, String> {
        self.steps_read = true;
        if !self.has_ours() {
            return Ok(Vec::new());
        }
        Ok(match self.works {
            // A new one every 40 s.
            Works::Until(..) => {
                let n = self.now.as_secs() / 40;
                vec![self.step(100 + n as u32, n * 40, "roomlerdw.exe")]
            }
            Works::StepThenNone(ends, _) if self.now >= ends => Vec::new(),
            Works::HangsInALibrary | Works::GoesAtItsEnd | Works::StepThenNone(..) => {
                vec![self.step(50, 30, "msiexec.exe")]
            }
            Works::HangsInAProgram | Works::HangsItselfAndInAStep => {
                vec![self.step(51, 30, "roomlerdw.exe")]
            }
            Works::HangsInAProgramByTheHelper { .. } => vec![
                self.step(50, 30, "MsiExec.exe"),
                self.step(51, 40, "roomlerdw.exe"),
            ],
            Works::ProgramsInTurn(left) => vec![self.step(100 + left, 30, "roomlerdw.exe")],
            Works::HangsItself => Vec::new(),
            Works::StepWorksUntil(..) => vec![self.at_work(50, 30, "msiexec.exe")],
            Works::ItselfWorksUntil(..) if !self.helper => Vec::new(),
            Works::ItselfWorksUntil(..) => vec![self.step(50, 30, "msiexec.exe")],
        })
    }

    fn installers_own(&mut self) -> Result<Process, String> {
        Ok(match self.works {
            Works::ItselfWorksUntil(..) => self.at_work(7, 1, "the installer's own"),
            _ => self.step(7, 1, "the installer's own"),
        })
    }

    fn end(&mut self, process: &Process, _with_its_own: bool) -> End {
        if self.no_rights {
            return End::Not("error 5".to_string());
        }
        if self.works == Works::GoesAtItsEnd && process.pid == 50 {
            self.end_ours(secs(4), true);
            return End::WasGone;
        }
        self.act(format!("end {} {}", process.pid, process.name));
        let (end, still) = self.told(self.slow);
        if process.pid == 7 {
            // Every installer that is open loses it.
            self.open = false;
            self.end_ours(still, self.registered);
        } else {
            match self.works {
                Works::HangsInALibrary
                | Works::StepWorksUntil(..)
                | Works::HangsInAProgramByTheHelper { then_hangs: false }
                | Works::ProgramsInTurn(1) => self.end_ours(still + secs(4), true),
                Works::HangsInAProgram => self.end_ours(still + secs(1), false),
                Works::HangsInAProgramByTheHelper { then_hangs: true } => {
                    self.works = Works::HangsInALibrary;
                }
                Works::ProgramsInTurn(left) => self.works = Works::ProgramsInTurn(left - 1),
                Works::HangsItselfAndInAStep => self.works = Works::HangsItself,
                Works::ItselfWorksUntil(..) => self.helper = false,
                _ => {}
            }
        }
        end
    }

    fn registered(&mut self) -> bool {
        self.registered
    }

    fn start_again(&mut self, how: Again) -> Result<Again, String> {
        let how = if self.repeats { how } else { Again::AsBefore };
        self.act(format!("run again {how:?}"));
        let next = self.tries.pop_front().unwrap_or_else(Try::goes_through);
        next.starts?;
        self.run = Some((self.now + next.takes, next.code));
        Ok(how)
    }

    fn did_nothing(&mut self) {
        self.act("it did nothing");
    }
}

/// What a process has done so far.
fn did(pid: u32, created: u64, cpu: Duration, moved: u64) -> Did {
    Did {
        pid,
        created,
        cpu,
        moved,
    }
}

/// The wait, and the recovery where the wait gives up.
fn watched(pc: &mut Pc) -> Result<i32, Recovered> {
    match wait(pc, &LIMITS, &mut |_| {}) {
        Run::Over(code) => Ok(code.expect("read")),
        Run::AtWork => Err(recover(pc, &LIMITS, &mut |_| {})),
    }
}

/// What the watcher did up to this change: ten minutes whatever runs, our client, every
/// `msiexec.exe`, and a second try that is ended after ten minutes too.
fn as_before(pc: &mut Pc) -> Result<i32, Recovered> {
    if let Run::Over(code) = pc.run(INSTALLER_BUDGET) {
        return Ok(code.expect("read"));
    }
    pc.end_client();
    pc.pause(secs(5));
    pc.end_every_installer();
    pc.pause(secs(5));
    let ended = |came, stuck_twice| {
        Err(Recovered {
            came,
            story: Vec::new(),
            stuck_twice,
        })
    };
    if let Err(why) = pc.start_again(Again::AsBefore) {
        return ended(Came::NotAgain(why), false);
    }
    match pc.run(INSTALLER_BUDGET) {
        Run::AtWork => {
            pc.act("end the second try");
            ended(Came::To(Run::AtWork), true)
        }
        over => ended(Came::To(over), false),
    }
}

/// Both ways over one computer: how the new one ended, with the computer after it, and
/// whether the way before left all well.
fn both(pc: impl Fn() -> Pc) -> (Recovered, Pc, bool) {
    let mut before = pc();
    let was_well = match as_before(&mut before) {
        Ok(code) => code == 0,
        Err(recovered) => before.all_is_well(&recovered),
    };
    let mut now = pc();
    let recovered = watched(&mut now).expect_err("it is given up");
    (recovered, now, was_well)
}

// ─── The wait ────────────────────────────────────────────────────────────

/// #5196 — while our service runs waiting costs nothing. The PC of the issue took
/// 32 min, and the way before ended its installer after ten.
#[test]
fn a_slow_install_is_waited_for_while_our_service_runs() {
    let pc = || Pc {
        service: vec![(Duration::ZERO, true), (mins(29), false)],
        first_over: Some((mins(32), 0)),
        ..Pc::stuck(Works::Until(mins(32), true))
    };
    let mut now = pc();
    assert_eq!(watched(&mut now), Ok(0));
    assert_eq!(now.now, mins(32));
    assert_eq!(now.acts(), [""; 0]);
    assert!(now.open);

    let mut before = pc();
    assert!(as_before(&mut before).is_err(), "it was ended");
    assert!(!before.open, "and the other program's with it");
}

/// A healthy update is over long before, and nothing is looked at.
#[test]
fn an_install_that_ends_in_its_time_is_only_waited_for() {
    let mut pc = Pc {
        first_over: Some((secs(27), 3010)),
        ..Pc::stuck(Works::Until(secs(27), true))
    };
    let mut said = Vec::new();
    let waited = wait(&mut pc, &LIMITS, &mut |s| said.push(s.to_string()));
    assert_eq!(waited, Run::Over(Some(3010)));
    assert_eq!(pc.now, secs(27));
    assert!(said.is_empty(), "{said:?}");
}

/// Each limit of the wait: with the service away ten minutes as ever, ten minutes from
/// when it goes away later, and 45 min in all while it runs.
#[test]
fn the_wait_has_a_limit_whatever_the_service_does() {
    let none = Duration::ZERO;
    let cases = [
        ("no service, a per-user install", vec![], mins(10)),
        (
            "away from early on",
            vec![(none, true), (secs(20), false)],
            mins(10),
        ),
        (
            "away after the look",
            vec![(none, true), (mins(12), false)],
            mins(22),
        ),
        ("it runs all the time", vec![(none, true)], mins(45)),
        (
            "away at the last moment",
            vec![(none, true), (mins(44), false)],
            mins(54),
        ),
    ];
    for (case, service, gives_up) in cases {
        let mut pc = Pc {
            service,
            ..Pc::stuck(Works::HangsItself)
        };
        assert_eq!(wait(&mut pc, &LIMITS, &mut |_| {}), Run::AtWork, "{case}");
        let off = pc.now.abs_diff(gives_up);
        assert!(off <= LIMITS.poll * 2, "{case}: {:?}", pc.now);
        assert_eq!(pc.acts(), [""; 0], "{case}");
    }
}

/// The record says meanwhile what is waited for.
#[test]
fn the_record_says_that_a_slow_install_is_waited_for() {
    let mut pc = Pc {
        service: vec![(Duration::ZERO, true)],
        ..Pc::stuck(Works::HangsItself)
    };
    let mut said = Vec::new();
    wait(&mut pc, &LIMITS, &mut |s| said.push(s.to_string()));
    assert_eq!(
        said,
        [
            "the installer is still at work after 10 min; the service runs meanwhile, so it is \
             waited for, up to 45 min"
        ]
    );
}

// ─── Our client, and the look at the lock ────────────────────────────────

/// Windows Installer goes on without the client and comes to its end: nothing else is
/// ended, and there is no second outage.
#[test]
fn an_install_that_finishes_by_itself_is_not_run_again() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::Until(secs(641), true)));
    assert_eq!(recovered.came, Came::ThroughAlone);
    assert_eq!(pc.acts(), ["end our client"]);
    assert!(pc.all_is_well(&recovered));
    assert!(!was_well, "the other program's installer was ended");
}

/// It took the install back: then the package runs again, as the first time.
#[test]
fn an_install_that_is_taken_back_by_itself_is_run_again() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::Until(secs(612), false)));
    assert_eq!(pc.acts(), ["end our client", "run again AsBefore"]);
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(!was_well);
}

/// An install that is at work goes from step to step. It is given its looks, and none
/// of its steps is taken for one that hangs.
#[test]
fn a_step_that_came_during_the_look_is_not_ended() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::Until(mins(14), true)));
    assert_eq!(recovered.came, Came::ThroughAlone);
    assert_eq!(pc.acts(), ["end our client"]);
    assert!(!was_well);
}

/// Nor is the service taken for one that hangs where its step has just ended by itself:
/// it puts files back or in place then, and has no step.
#[test]
fn an_install_whose_step_has_just_ended_is_at_work() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::StepThenNone(secs(630), secs(700))));
    assert_eq!(recovered.came, Came::ThroughAlone);
    assert_eq!(pc.acts(), ["end our client"]);
    assert!(pc.all_is_well(&recovered));
    assert!(!was_well);
}

// ─── Slow is not stuck ───────────────────────────────────────────────────

const MORE_TIME: &str = "our install was still at work, so it was given more time, up to 15 min";
const STUCK_ALL_THE_SAME: &str = "came to no end, which counts as stuck";

/// One and the same step, for longer than a look, that works: it is not ended, and the
/// record says why it took so long.
#[test]
fn a_step_that_works_is_not_ended() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::StepWorksUntil(mins(18), true)));
    assert_eq!(recovered.came, Came::ThroughAlone);
    assert_eq!(pc.acts(), ["end our client"]);
    assert!(pc.all_is_well(&recovered));
    assert_eq!(
        recovered.story,
        [
            "the installer that was waited for was ended",
            MORE_TIME,
            "Windows Installer had finished the install by itself"
        ]
    );
    assert!(!was_well);
}

/// Nor is the process of Windows Installer's service while it copies files, puts them back
/// or looks for files in use, with no step at all. The helper of the library steps, which
/// is idle meanwhile, is not taken for a step that hangs.
#[test]
fn an_installer_that_works_itself_is_not_ended_nor_its_idle_helper() {
    for registered in [true, false] {
        let works = Works::ItselfWorksUntil(mins(25), registered);
        let (recovered, pc, was_well) = both(|| Pc::stuck(works));
        let want: &[&str] = if registered {
            &["end our client"]
        } else {
            &["end our client", "run again AsBefore"]
        };
        assert_eq!(pc.acts(), want);
        assert!(pc.all_is_well(&recovered), "{recovered:?}");
        assert!(recovered.story.contains(&MORE_TIME.to_string()));
        assert!(!was_well);
    }
}

/// What goes round in a circle works as well. So that time has an end, and then it counts
/// as stuck: a step is ended, and the service's process.
#[test]
fn an_install_that_works_without_an_end_is_ended_at_the_limit() {
    let ends = (mins(10) + LIMITS.look + LIMITS.at_work).as_secs();
    let close = |at: u64| (ends - 5..=ends + LIMITS.look.as_secs() * 2).contains(&at);
    for (works, did, again) in [
        (
            Works::StepWorksUntil(NEVER, true),
            "end 50",
            "run again EveryStep",
        ),
        (
            Works::ItselfWorksUntil(NEVER, true),
            "end 7",
            "run again AsBefore",
        ),
        (Works::Until(NEVER, true), "end 7", "run again AsBefore"),
    ] {
        let mut pc = Pc::stuck(works);
        let recovered = watched(&mut pc).unwrap_err();
        assert!(close(pc.at(did)), "{works:?}: {:?}", pc.did);
        assert_eq!(pc.acts().last(), Some(&again), "{works:?}");
        assert_eq!(recovered.came, Came::To(Run::Over(Some(0))), "{works:?}");
        let said = |words: &str| recovered.story.iter().filter(|s| s.contains(words)).count();
        assert_eq!(said(MORE_TIME), 1, "{recovered:?}");
        assert_eq!(said(STUCK_ALL_THE_SAME), 1, "{recovered:?}");
    }
}

/// What counts as work in one look, and what does not.
#[test]
fn a_process_worked_when_its_numbers_grew() {
    let enough_cpu = secs(1);
    let enough_moved = 1 << 20;
    assert_eq!(LIMITS.of_a_look_at_work(), (enough_cpu, enough_moved));
    let of = |did: Vec<Did>| Process {
        did,
        ..Pc::stuck(Works::HangsItself).step(50, 30, "msiexec.exe")
    };
    let worked = |then, now| Done::between(&of(then), &of(now)).is_work(&LIMITS);
    let own = |cpu, moved| did(50, 30, cpu, moved);
    let child = |pid, cpu| did(pid, 40, cpu, 0);
    let (cpu, moved) = (secs(100), 7 << 30);
    let before = own(cpu, moved);
    let little = Duration::from_millis(999);
    for (case, then, now, is) in [
        ("it stood still", vec![before], vec![before], false),
        (
            "it woke up now and then",
            vec![before],
            vec![own(cpu + little, moved + enough_moved - 1)],
            false,
        ),
        (
            "it computed",
            vec![before],
            vec![own(cpu + enough_cpu, moved)],
            true,
        ),
        (
            "it copied",
            vec![before],
            vec![own(cpu, moved + enough_moved)],
            true,
        ),
        (
            "what it started computed",
            vec![before, child(60, secs(1))],
            vec![before, child(60, secs(2))],
            true,
        ),
        (
            "what it started stood still",
            vec![before, child(60, secs(1))],
            vec![before, child(60, secs(1))],
            false,
        ),
        (
            "it goes from one to the next",
            vec![before, child(60, secs(9))],
            vec![before, child(61, Duration::ZERO)],
            true,
        ),
        (
            "it started one",
            vec![before],
            vec![before, child(60, Duration::ZERO)],
            true,
        ),
        (
            "the last of them ended",
            vec![before, child(60, secs(9))],
            vec![before],
            true,
        ),
        ("its numbers cannot be read", vec![], vec![], false),
        (
            "they could not be read at first",
            vec![],
            vec![before],
            false,
        ),
        ("they cannot be read any more", vec![before], vec![], false),
    ] {
        assert_eq!(worked(then, now), is, "{case}");
    }
    // In a shorter look it has to be as much less.
    let short = Limits {
        look: secs(6),
        ..LIMITS
    };
    let tenth = (Duration::from_millis(100), (1 << 20) / 10);
    assert_eq!(short.of_a_look_at_work(), tenth);
}

/// Another program's install got in after ours was over. Nothing of it is ended, and
/// the second try comes after it.
#[test]
fn another_programs_install_is_waited_for_and_never_ended() {
    let (recovered, pc, was_well) = both(|| Pc {
        others: vec![(secs(602), secs(900))],
        ..Pc::stuck(Works::Until(secs(602), false))
    });
    assert_eq!(pc.acts(), ["end our client", "run again AsBefore"]);
    assert!(pc.at("run again") >= 900);
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(
        recovered
            .story
            .join("; ")
            .contains("nothing of it was ended")
    );
    assert!(!was_well, "the way before ended it at its work");
}

/// One that does not come to an end keeps the device only so long, and is left too.
#[test]
fn another_programs_install_that_stays_is_waited_for_only_so_long() {
    let mut pc = Pc {
        others: vec![(secs(602), mins(600))],
        ..Pc::stuck(Works::Until(secs(602), false))
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(pc.acts(), ["end our client"]);
    assert!(!pc.broke_theirs);
    let Came::NotAgain(why) = &recovered.came else {
        panic!("{recovered:?}");
    };
    assert!(why.contains("another program's install"), "{why}");
    assert!(pc.now <= mins(21), "{:?}", pc.now);
}

/// A `msiexec` that somebody starts meanwhile holds the lock for a moment and ends with
/// 1618. Ours hangs on, and is not taken for over.
#[test]
fn an_installer_that_passes_by_does_not_end_the_look() {
    let mut pc = Pc {
        passes: vec![secs(610), secs(640)],
        ..Pc::stuck(Works::HangsInALibrary)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 50 msiexec.exe",
            "run again EveryStep"
        ]
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
}

// ─── The step that hangs ─────────────────────────────────────────────────

/// A library step that was ended counts as done: Windows goes on and registers the
/// version. So the second try asks for every step, or it would do nothing.
#[test]
fn a_library_step_that_hangs_is_ended_alone_and_every_step_runs_again() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::HangsInALibrary));
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 50 msiexec.exe",
            "run again EveryStep"
        ]
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(!was_well);
    let story = recovered.story.join("; ");
    assert!(
        story.contains("a step of it that hung was cut short (msiexec.exe"),
        "{story}"
    );
    assert!(story.contains("registered the new version"), "{story}");
}

/// One that went by itself before it could be ended was not cut short: the install is
/// whole, and there is nothing to run again.
#[test]
fn a_step_that_went_before_its_end_was_not_cut_short() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::GoesAtItsEnd));
    assert_eq!(recovered.came, Came::ThroughAlone);
    assert_eq!(pc.acts(), ["end our client"]);
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(!was_well);
}

/// A program hangs beside the idle helper of the library steps: the program is ended
/// alone, and the helper has the steps after it. It is ended only where it hangs itself,
/// with no program there.
#[test]
fn a_program_that_hangs_is_ended_before_the_helper_beside_it() {
    let works = |then_hangs| Works::HangsInAProgramByTheHelper { then_hangs };
    let (recovered, pc, was_well) = both(|| Pc::stuck(works(false)));
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 51 roomlerdw.exe",
            "run again EveryStep"
        ]
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(!was_well);

    let mut pc = Pc::stuck(works(true));
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 51 roomlerdw.exe",
            "end 50 msiexec.exe",
            "run again EveryStep"
        ]
    );
    let between = pc.at("end 50") - pc.at("end 51");
    assert!(between >= LIMITS.look.as_secs(), "a look: {:?}", pc.did);
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
}

/// Every program of ours hangs, one after the other: each is ended in a look of its own,
/// five of them. After the last look the service's process is ended, and never in the
/// same look as a step.
#[test]
fn programs_that_hang_in_turn_are_ended_one_a_look() {
    let ended = |n: u32| -> Vec<String> {
        let steps = (0..5).map(|i| format!("end {} roomlerdw.exe", 100 + n - i));
        [vec!["end our client".to_string()], steps.collect()].concat()
    };
    let mut pc = Pc::stuck(Works::ProgramsInTurn(5));
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(
        pc.acts(),
        [ended(5), vec!["run again EveryStep".to_string()]].concat()
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");

    let mut pc = Pc::stuck(Works::ProgramsInTurn(600));
    let _ = watched(&mut pc);
    let acts = pc.acts();
    assert_eq!(acts[..6], ended(600), "{acts:?}");
    assert_eq!(acts[6], "end 7 the installer's own", "{acts:?}");
    let between = pc.did[6].0 - pc.did[5].0;
    assert!(between >= LIMITS.look.as_secs(), "a look: {:?}", pc.did);
}

/// A process that Windows was told to end, and that is there for some seconds more, was
/// cut short. The next look decides, and the service's process is left alone.
#[test]
fn a_step_that_is_slow_to_go_was_cut_short_all_the_same() {
    for (works, slow, again) in [
        (Works::HangsInAProgram, 8, "run again AsBefore"),
        // The version is registered a second after the wait for its end: not by itself.
        (Works::HangsInALibrary, 6, "run again EveryStep"),
    ] {
        let mut pc = Pc {
            slow: Some(secs(slow)),
            ..Pc::stuck(works)
        };
        let recovered = watched(&mut pc).unwrap_err();
        let acts = pc.acts();
        assert_eq!(acts.len(), 3, "{acts:?}");
        assert!(acts[1].starts_with("end 5"), "{acts:?}");
        assert_eq!(acts[2], again);
        assert!(pc.all_is_well(&recovered), "{recovered:?}");
        let story = recovered.story.join("; ");
        assert!(story.contains("was told to end"), "{story}");
        assert!(story.contains("still there 5 s later"), "{story}");
        assert!(!story.contains("could not be ended"), "{story}");
    }
}

/// One that never goes is told once. After a whole look more the service's process is
/// next, and what is said of that one is what became of it.
#[test]
fn a_step_that_never_goes_is_told_once_and_then_the_installers_process_is_ended() {
    let mut pc = Pc {
        slow: Some(NEVER),
        ..Pc::stuck(Works::HangsInAProgram)
    };
    let recovered = watched(&mut pc).unwrap_err();
    let acts = pc.acts();
    assert_eq!(
        acts[..3],
        [
            "end our client",
            "end 51 roomlerdw.exe",
            "end 7 the installer's own"
        ],
        "{acts:?}"
    );
    let between = pc.at("end 7") - pc.at("end 51");
    assert!(between >= LIMITS.look.as_secs(), "a look: {:?}", pc.did);
    let Came::NotAgain(why) = &recovered.came else {
        panic!("{recovered:?}");
    };
    assert!(why.contains("on the first try"), "{why}");

    // The service's process alone: the look after its end is the one there always is.
    let mut pc = Pc {
        slow: Some(secs(9)),
        ..Pc::stuck(Works::HangsItself)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 7 the installer's own",
            "run again AsBefore"
        ]
    );
    let story = recovered.story.join("; ");
    assert!(
        story.contains("its process was told to end and was still there 5 s later"),
        "{story}"
    );
    assert!(story.contains("has to be started again"), "{story}");
}

/// Only a per-Machine run can be asked for every step. What the record says is how the
/// package ran, and not what was wanted.
#[test]
fn the_record_says_how_the_package_was_run_again() {
    for (repeats, said) in [
        (true, "the package was run again, with every step of it"),
        (false, "the package was run again"),
    ] {
        let mut pc = Pc {
            repeats,
            ..Pc::stuck(Works::HangsInALibrary)
        };
        let recovered = watched(&mut pc).unwrap_err();
        let last = recovered.story.last().map(String::as_str);
        assert_eq!(last, Some(said), "{recovered:?}");
    }
}

/// A program that was ended makes Windows take the install back.
#[test]
fn a_program_that_hangs_is_ended_alone_and_the_package_runs_as_before() {
    let (recovered, pc, was_well) = both(|| Pc::stuck(Works::HangsInAProgram));
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 51 roomlerdw.exe",
            "run again AsBefore"
        ]
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(!was_well);
}

/// Which of the service's children are ours: none that is older than our client, none
/// that helps another installer's window, and none that cannot be told. A program is no
/// such helper, whatever its own arguments end in.
#[test]
fn only_the_steps_of_our_own_install_are_ours() {
    let called = |name: &str, pid, created, line: Option<&str>| Process {
        pid,
        created,
        name: name.to_string(),
        age: secs(1),
        line: line.map(str::to_string),
        did: Vec::new(),
    };
    let child = |pid, created, line| called("MsiExec.exe", pid, created, line);
    let helper = |kind: &str| format!(r"C:\Windows\System32\MsiExec.exe -Embedding 2616{kind}");
    let children = vec![
        child(1, 99, Some(&helper(r" E Global\MSI0000"))),
        child(2, 100, Some(&helper(r" E Global\MSI0000"))),
        child(3, 150, Some(&helper(" C"))),
        child(4, 150, Some(&helper(" C  "))),
        called(
            "roomlerdw.exe",
            5,
            150,
            Some(r#""C:\Program Files\Roomler\roomlerdw.exe" service install"#),
        ),
        child(6, 150, None),
        child(7, 150, Some(&helper(""))),
        called(
            "roomlerdw.exe",
            8,
            150,
            Some(r#""C:\Program Files\Roomler\roomlerdw.exe" clean C"#),
        ),
    ];
    let ours = |since| -> Vec<u32> {
        let ours = of_our_install(children.clone(), since);
        ours.iter().map(|p| p.pid).collect()
    };
    assert_eq!(ours(after(100)), [2, 5, 7, 8]);
    // A client whose start could not be read makes nothing ours.
    assert_eq!(ours(after(0)), [0u32; 0]);
}

// ─── Windows Installer's own process ─────────────────────────────────────

/// A hang inside it has no step: its process is ended after the look, by its number.
/// The install is suspended then, so the package runs as the first time.
#[test]
fn a_hang_in_the_installer_itself_ends_its_process_last() {
    for works in [Works::HangsItself, Works::HangsItselfAndInAStep] {
        let mut pc = Pc {
            // What the registry says of an install that is suspended counts for nothing.
            registered: true,
            ..Pc::stuck(works)
        };
        let recovered = watched(&mut pc).unwrap_err();
        let acts = pc.acts();
        let at = acts.iter().position(|a| *a == "end 7 the installer's own");
        assert_eq!(at, Some(acts.len() - 2), "{acts:?}");
        assert_eq!(acts.last(), Some(&"run again AsBefore"), "{acts:?}");
        assert_eq!(recovered.came, Came::To(Run::Over(Some(0))));
        assert!(pc.at("end 7") >= 660, "{:?}", pc.did);
        let story = recovered.story.join("; ");
        assert!(story.contains("has to be started again"), "{story}");
    }
}

/// It stays alone for as long as anybody holds the lock.
#[test]
fn the_installers_process_is_not_ended_while_somebody_holds_the_lock() {
    /// The lock is taken in the moment between the look and the end: once the process
    /// was read for the second time, after the look.
    struct TakenThen(Pc, u32);
    impl InstallHost for TakenThen {
        fn awake(&mut self) -> Duration {
            self.0.awake()
        }
        fn pause(&mut self, d: Duration) {
            self.0.pause(d);
        }
        fn service_runs(&mut self) -> bool {
            self.0.service_runs()
        }
        fn run(&mut self, wait: Duration) -> Run {
            self.0.run(wait)
        }
        fn lock(&mut self) -> Lock {
            self.0.lock()
        }
        fn end_client(&mut self) -> End {
            self.0.end_client()
        }
        fn steps(&mut self) -> Result<Vec<Process>, String> {
            self.0.steps()
        }
        fn installers_own(&mut self) -> Result<Process, String> {
            let own = self.0.installers_own();
            self.1 += 1;
            if self.1 == 2 {
                let now = self.0.now;
                self.0.works = Works::Until(now, false);
                self.0.others = vec![(now, now + secs(30))];
            }
            own
        }
        fn end(&mut self, process: &Process, its: bool) -> End {
            self.0.end(process, its)
        }
        fn registered(&mut self) -> bool {
            self.0.registered()
        }
        fn start_again(&mut self, how: Again) -> Result<Again, String> {
            self.0.start_again(how)
        }
        fn did_nothing(&mut self) {
            self.0.did_nothing();
        }
    }
    let mut pc = TakenThen(Pc::stuck(Works::HangsItself), 0);
    assert_eq!(wait(&mut pc, &LIMITS, &mut |_| {}), Run::AtWork);
    let recovered = recover(&mut pc, &LIMITS, &mut |_| {});
    assert_eq!(pc.0.acts(), ["end our client", "run again AsBefore"]);
    assert!(pc.0.all_is_well(&recovered), "{recovered:?}");
}

/// A `msiexec` that somebody starts at the last look holds the lock for a moment, ends
/// with 1618, and says nothing of ours, which hangs on. The look is made again. A version
/// that is registered before its install is over changes nothing of that.
#[test]
fn an_installer_that_passes_by_at_the_last_look_does_not_end_the_recovery() {
    for registered in [false, true] {
        let mut pc = Pc {
            passers: 1,
            registered,
            ..Pc::stuck(Works::HangsItself)
        };
        let recovered = watched(&mut pc).unwrap_err();
        assert_eq!(
            pc.acts(),
            [
                "end our client",
                "end 7 the installer's own",
                "run again AsBefore"
            ],
            "{registered}"
        );
        assert_eq!(recovered.came, Came::To(Run::Over(Some(0))), "{registered}");
    }
}

/// One at every last look does not keep the watcher for ever. Nothing of the service was
/// ended then, and the record does not say that our install came to an end.
#[test]
fn an_installer_that_passes_by_at_every_last_look_leaves_ours_unended() {
    let mut pc = Pc {
        passers: u32::MAX,
        registered: true,
        ..Pc::stuck(Works::HangsItself)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(pc.acts(), ["end our client"]);
    assert_eq!(u32::MAX - pc.passers, LIMITS.looks, "the looks are counted");
    assert!(pc.now <= LIMITS.longest(), "{:?}", pc.now);
    let Came::NotAgain(why) = &recovered.came else {
        panic!("{recovered:?}");
    };
    assert!(why.contains("on the first try"), "{why}");
    let story = recovered.story.join("; ");
    assert!(!story.contains("by itself"), "{story}");
    assert!(
        story.contains("was not ended: another installer had just begun"),
        "{story}"
    );
}

// ─── The second try ──────────────────────────────────────────────────────

/// Hole 1 — an install that got in first ends it with 1618. The way before stopped
/// there, with the device's files half replaced at worst.
#[test]
fn a_second_try_that_finds_another_install_is_made_once_more() {
    let (recovered, pc, was_well) = both(|| Pc {
        tries: VecDeque::from([
            Try {
                code: ANOTHER_INSTALL_RUNS,
                takes: secs(3),
                ..Try::goes_through()
            },
            Try::goes_through(),
        ]),
        // It begins as ours was looked for, and is over four minutes later.
        others: vec![(secs(613), secs(850))],
        ..Pc::stuck(Works::Until(secs(612), false))
    });
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "run again AsBefore",
            "it did nothing",
            "run again AsBefore"
        ]
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(pc.did[3].0 >= 850, "after that one: {:?}", pc.did);
    assert!(!was_well);
}

/// So is one that did not start, and then as the first time: what kept it can be the
/// record that only a run with every step needs.
#[test]
fn a_second_try_that_does_not_start_is_made_once_more() {
    let refused = Try {
        starts: Err("in use".to_string()),
        ..Try::goes_through()
    };
    let (recovered, pc, was_well) = both(|| Pc {
        tries: VecDeque::from([refused.clone(), Try::goes_through()]),
        ..Pc::stuck(Works::HangsInALibrary)
    });
    assert_eq!(
        pc.acts()[2..],
        ["run again EveryStep", "run again AsBefore"],
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert!(!was_well);

    let mut pc = Pc {
        tries: VecDeque::from([refused.clone(), refused]),
        ..Pc::stuck(Works::HangsInAProgram)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(recovered.came, Came::NotAgain("in use".to_string()));
    assert_eq!(pc.acts().len(), 4, "twice, and no more: {:?}", pc.did);
}

/// The second try is never ended. The way before did, and left Windows Installer at work
/// with nobody to see to it.
#[test]
fn a_second_try_that_hangs_is_left_at_work_and_said() {
    let hangs = || Pc {
        tries: VecDeque::from([Try {
            takes: mins(600),
            ..Try::goes_through()
        }]),
        ..Pc::stuck(Works::HangsInAProgram)
    };
    let mut pc = hangs();
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(recovered.came, Came::To(Run::AtWork));
    assert!(recovered.stuck_twice, "it counts for the release (#5125)");
    assert_eq!(pc.acts().last(), Some(&"run again AsBefore"));
    assert!(pc.now.saturating_sub(secs(pc.at("run again"))) >= LIMITS.again);

    let mut before = hangs();
    let _ = as_before(&mut before);
    assert_eq!(before.acts().last(), Some(&"end the second try"));
}

/// A watcher without the right to end anything says so and waits on. A second try over
/// an installer that lives would only end with 1618, after a prompt.
#[test]
fn a_watcher_that_may_end_nothing_says_so_and_waits_on() {
    let mut pc = Pc {
        no_rights: true,
        first_over: Some((mins(17), 0)),
        ..Pc::stuck(Works::Until(mins(17), true))
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(recovered.came, Came::To(Run::Over(Some(0))));
    assert_eq!(pc.acts(), [""; 0]);
    assert!(recovered.story[0].contains("error 5"), "{recovered:?}");

    let mut pc = Pc {
        no_rights: true,
        ..Pc::stuck(Works::HangsItself)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(recovered.came, Came::To(Run::AtWork));
    assert!(!recovered.stuck_twice, "there was no second try");
}

/// Our client can be slow to go as well. Until it has gone the lock is its own, and so
/// it is waited for, one look long. Only one that stays could not be ended.
#[test]
fn a_client_that_is_slow_to_go_was_ended() {
    let mut pc = Pc {
        slow_client: Some(secs(50)),
        ..Pc::stuck(Works::HangsInALibrary)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(
        pc.acts(),
        [
            "end our client",
            "end 50 msiexec.exe",
            "run again EveryStep"
        ]
    );
    assert!(pc.all_is_well(&recovered), "{recovered:?}");
    assert_eq!(
        recovered.story[0], "the installer that was waited for was ended",
        "{recovered:?}"
    );

    let mut pc = Pc {
        slow_client: Some(NEVER),
        ..Pc::stuck(Works::HangsInALibrary)
    };
    let recovered = watched(&mut pc).unwrap_err();
    assert_eq!(recovered.came, Came::To(Run::AtWork));
    assert_eq!(pc.acts(), ["end our client"]);
    let said = "the installer could not be ended (still there 60 s later), so nothing was; it was \
                waited for";
    assert_eq!(recovered.story, [said]);
}

/// One that goes later than that leaves with the code it was told to end with. That is no
/// word of the installer's: what it left is looked at, as if it had gone at once.
#[test]
fn a_client_that_goes_late_says_nothing_of_the_install() {
    let late = |works| {
        let mut pc = Pc {
            slow_client: Some(secs(70)),
            ..Pc::stuck(works)
        };
        let recovered = watched(&mut pc).unwrap_err();
        assert!(pc.all_is_well(&recovered), "{recovered:?}");
        assert_eq!(recovered.story[1], "it went after all", "{recovered:?}");
        (pc.acts().join(", "), recovered.came)
    };
    // The install came to its end meanwhile, and the new version is in.
    assert_eq!(
        late(Works::Until(secs(640), true)),
        ("end our client".to_string(), Came::ThroughAlone)
    );
    // It hangs on.
    assert_eq!(
        late(Works::HangsInALibrary).0,
        "end our client, end 50 msiexec.exe, run again EveryStep"
    );
}

/// One that ends right at the limit is over, and nothing is ended.
#[test]
fn an_install_that_ends_at_the_limit_is_over() {
    let mut pc = Pc {
        first_over: Some((mins(10), 1603)),
        ..Pc::stuck(Works::Until(mins(10), false))
    };
    pc.now = mins(10);
    let recovered = recover(&mut pc, &LIMITS, &mut |_| {});
    assert_eq!(recovered.came, Came::To(Run::Over(Some(1603))));
    assert_eq!(pc.acts(), [""; 0]);
    assert!(recovered.story.is_empty());
}

/// Every way through is over in [`Limits::longest`], the time the record, the staging
/// folder and the others go by.
#[test]
fn no_way_through_takes_longer_than_the_longest() {
    let late = || vec![(Duration::ZERO, true), (mins(44), false)];
    let for_ever = || Try {
        takes: mins(600),
        ..Try::goes_through()
    };
    let works = [
        Works::Until(mins(600), true),
        Works::Until(mins(56), false),
        Works::HangsInALibrary,
        Works::HangsInAProgram,
        Works::HangsItself,
        Works::HangsItselfAndInAStep,
        Works::HangsInAProgramByTheHelper { then_hangs: true },
        Works::ProgramsInTurn(600),
        Works::StepWorksUntil(NEVER, true),
        Works::ItselfWorksUntil(NEVER, false),
    ];
    // Who is slow to go: nobody, our client, and everything besides.
    let slow = [
        (None, None),
        (None, Some(secs(59))),
        (None, Some(mins(19))),
        (None, Some(NEVER)),
        (Some(secs(59)), Some(secs(59))),
        (Some(secs(59)), Some(mins(19))),
        (Some(NEVER), None),
    ];
    for works in works {
        for (no_rights, passers, (slow, slow_client)) in [(false, 0), (true, 0), (false, u32::MAX)]
            .into_iter()
            .flat_map(|(no, passers)| slow.map(|slow| (no, passers, slow)))
        {
            for others in [
                vec![],
                vec![(mins(57), mins(66))],
                vec![(mins(57), mins(600))],
            ] {
                let mut pc = Pc {
                    service: late(),
                    no_rights,
                    passers,
                    slow,
                    slow_client,
                    others: others.clone(),
                    tries: VecDeque::from([
                        Try {
                            code: ANOTHER_INSTALL_RUNS,
                            takes: secs(3),
                            ..Try::goes_through()
                        },
                        for_ever(),
                    ]),
                    ..Pc::stuck(works)
                };
                let _ = watched(&mut pc);
                assert!(
                    pc.now <= LIMITS.longest(),
                    "{works:?} {no_rights} {passers} {slow:?} {slow_client:?} {others:?}: {:?}",
                    pc.now
                );
            }
        }
    }
}

/// The record has the story after every step, for a watcher that is ended in the middle.
#[test]
fn the_record_has_each_step_as_it_is_made() {
    let mut pc = Pc::stuck(Works::HangsInALibrary);
    let mut told = Vec::new();
    wait(&mut pc, &LIMITS, &mut |_| {});
    recover(&mut pc, &LIMITS, &mut |so_far| {
        told.push(so_far.to_string())
    });
    assert_eq!(told.len(), 4, "{told:#?}");
    for pair in told.windows(2) {
        assert!(pair[1].starts_with(&pair[0]), "{told:#?}");
    }
}

// ─── The verdict ─────────────────────────────────────────────────────────

/// What the record says in plain words, for each way it can end.
#[test]
fn the_verdict_says_what_was_ended_and_how_it_went() {
    use InstallStatus::*;
    let story = vec!["a step of it that hung was cut short".to_string()];
    let cases = [
        (Came::ThroughAlone, None, SucceededVerified, "new binary"),
        (
            Came::To(Run::Over(Some(0))),
            Some(0),
            SucceededVerified,
            "new binary",
        ),
        (
            Came::To(Run::Over(Some(3010))),
            Some(3010),
            SucceededVerified,
            "a reboot was asked for",
        ),
        (
            Came::To(Run::Over(Some(1603))),
            Some(1603),
            InstallerFailed,
            "the installer exited with 1603",
        ),
        (Came::To(Run::AtWork), None, Timeout, "was left at work"),
        (
            Came::NotAgain("no".to_string()),
            None,
            Timeout,
            "was not run again: no",
        ),
    ];
    for (came, code, status, words) in cases {
        let mut outcome = InstallOutcome {
            installer_pid: 42,
            installer_path: "x.msi".to_string(),
            expected_version: "agent-v0.4.278".to_string(),
            started_unix: 1000,
            finished_unix: None,
            // Of the first try: nothing says so now.
            installer_exit_code: Some(1),
            new_binary_path: None,
            new_binary_version: None,
            status: InProgress,
            note: String::new(),
            daemon: None,
            watcher: None,
            missing_service: None,
        };
        let recovered = Recovered {
            came: came.clone(),
            story: story.clone(),
            stuck_twice: false,
        };
        verdict(&mut outcome, &recovered, |outcome| {
            outcome.status = SucceededVerified;
            outcome.note = "new binary".to_string();
        });
        assert_eq!(outcome.installer_exit_code, code, "{came:?}");
        assert_eq!(outcome.status, status, "{came:?}");
        assert!(
            outcome.note.starts_with(&format!("{}; ", story[0])),
            "{}",
            outcome.note
        );
        assert!(outcome.note.contains(words), "{came:?}: {}", outcome.note);
    }
}

/// The switch: only `0` brings the way before back.
#[test]
fn only_a_zero_turns_it_off() {
    for (value, wanted) in [
        (None, true),
        (Some("1"), true),
        (Some(""), true),
        (Some("0"), false),
        (Some(" 0 "), false),
    ] {
        assert_eq!(only_ours_wanted(value), wanted, "{value:?}");
    }
}

// ─── The service, after it ───────────────────────────────────────────────

/// A stopped service, and an install that is at work until then.
struct Stopped {
    clock: Rc<Cell<Duration>>,
    installs_until: Duration,
    start_waits: Duration,
    started_at: Option<Duration>,
}

impl ServiceHandle for Stopped {
    fn look(&mut self) -> ServiceLook {
        match self.started_at {
            Some(_) => ServiceLook::Running,
            None => ServiceLook::Stopped,
        }
    }
    fn start(&mut self) -> Result<(), u32> {
        self.started_at.get_or_insert(self.clock.get());
        Ok(())
    }
    fn start_waits(&self) -> Duration {
        self.start_waits
    }
    fn install_runs(&mut self) -> bool {
        self.clock.get() < self.installs_until
    }
}

fn started(installs_until: Duration, start_waits: Duration) -> (Duration, ServiceVerdict) {
    let clock = Rc::new(Cell::new(Duration::ZERO));
    let mut service = Stopped {
        clock: clock.clone(),
        installs_until,
        start_waits,
        started_at: None,
    };
    let tick = clock.clone();
    let settled = settle_service(
        "Roomler",
        &mut service,
        || clock.get(),
        |d| tick.set(tick.get() + d),
    );
    (service.started_at.expect("started"), settled.verdict)
}

/// Hole 2 — our stopped service is not started while an installer can be replacing its
/// files, and is started however long that one runs.
#[test]
fn a_stopped_service_waits_for_the_installer_and_is_started_all_the_same() {
    let quiet = super::super::missing_service::INSTALLER_QUIET_BUDGET;
    assert_eq!(
        started(Duration::ZERO, quiet),
        (Duration::ZERO, ServiceVerdict::Running)
    );
    let (at, verdict) = started(secs(100), quiet);
    assert!(at >= secs(100) && at < secs(102), "{at:?}");
    assert_eq!(verdict, ServiceVerdict::Running);
    // Longer than the settle's own time: that time is not used up by the wait.
    let (at, verdict) = started(mins(600), quiet);
    assert!(at >= quiet && at < quiet + secs(2), "{at:?}");
    assert_eq!(verdict, ServiceVerdict::Running);
    // Switched off, it is started at once, as it was before.
    assert_eq!(started(secs(100), Duration::ZERO).0, Duration::ZERO);
}
