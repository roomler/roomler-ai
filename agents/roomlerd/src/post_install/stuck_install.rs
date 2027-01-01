// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5379, #5196 — an update of ours that does not come to its end: only what
//! belongs to it is ended, in steps of growing force, and none of them leaves the
//! device without its service.
//!
//! Up to this the watcher ended every `msiexec.exe` on the computer after ten
//! minutes: also an installer of another program that stood open just then, and
//! also an install of ours that was slow and not stuck.
//!
//! ## What tells whose install runs
//!
//! Windows Installer runs one install at a time. Its service does the work, and the
//! program that asked for it, the client, only waits. The lock `Global\_MSIExecute`
//! is there as long as the service has an install, and the client holds it while it
//! lives (read on Windows Server 2022 and 2025, as everything below). So once OUR
//! client is ended:
//!
//! | The lock | What it means | What is done |
//! |---|---|---|
//! | gone | Windows finished our install by itself, or took it back | look which |
//! | there, held | another program's install is at work | nothing of it is ended; it is waited for |
//! | there, not held | the service hangs on OUR install | the next step |
//!
//! ## The steps
//!
//! 1. **The wait.** Ten minutes, as ever. With our own service away at their end the
//!    installer is given up, also where the service went away only a moment before:
//!    what follows looks whether it is at work ("Slow is not stuck", below). While the
//!    service runs the wait goes on, for the device is online then
//!    ([`Limits::in_all`]), and a service that goes away later gives it ten minutes
//!    from there.
//! 2. **Our client**, and a look at the lock.
//! 3. **The step that hangs**: a child of the service's process that began after our
//!    client did, has lived through the whole look and did nothing in it. A program
//!    goes first and alone: it is what Windows Installer waits for, and the helper of
//!    the library steps stands beside it idle, with steps still to come that would go
//!    with it. That helper is ended only where no program is among those that hang.
//!    Never the helper of an installer's window part ([`helps_a_window`]): that is
//!    another program's, and an installer whose helper is ended stays stuck.
//! 4. **The process of Windows Installer's service itself**, and only while the lock
//!    is there and not held. An installer of another program that is open then ends
//!    with 1603, so this comes last, and never right after the end of a step: a look
//!    is between the two.
//! 5. **The second try**, which is never ended.
//!
//! Every end is of one process, by its number and its start time: Windows gives the
//! number of a process that has ended to a new one. An end that Windows has taken
//! counts, also where the process is still there some seconds later
//! ([`End::Told`]): it goes once the system lets go of it, and the next look decides.
//!
//! ## Without administrator rights
//!
//! The process of Windows Installer's service is the system's, and Windows gives an
//! ordinary process no look into it (error 5). Without it nothing says which processes
//! are steps of ours. So in a per-user install without those rights the watcher can end
//! only its own client. Slow and stuck cannot be told apart there either: what is left is
//! to wait for the lock, for [`Limits::others`]. Once it is gone the package runs again,
//! and with the lock still there it does not.
//!
//! ## Slow is not stuck
//!
//! Before anything of the service is ended the install is asked whether it WORKED in
//! that look ([`Done`]): each of its steps with what it has started, and the
//! service's own process, which copies the files, puts them back and looks for files
//! in use, with no step meanwhile. Any one of them is enough, for the service does one
//! thing at a time: while it copies, the helper of the library steps is there for the
//! whole look and idle, and ending that one would cut a step that was still to come.
//! Worked means one look more, up to [`Limits::at_work`] in all. An install that goes
//! round in a circle works too, so past that limit it counts as stuck.
//!
//! Measured for #5196: a look for files in use keeps one core busy all the time. NOT
//! known are the numbers of a real hang: nobody has read them on a device. One that is
//! taken for work costs that limit and no more, and the record says it. The watcher's
//! log has the numbers of every look, so the next one tells.
//!
//! ## What a step that was cut short leaves
//!
//! It depends on the kind of the step, and not on what the package says of it alone. A
//! LIBRARY step that is ended counts as done, one that has to succeed
//! (`Return='check'`) as well: Windows goes on without it (8 of 8 measured). A PROGRAM
//! step that has to succeed makes Windows take the install back.
//!
//! So the new version can be registered with one of its steps skipped, and a plain
//! second run of an installed product replaces nothing. That is why the watcher looks
//! what is registered and then asks for every step again ([`Again::EveryStep`]).
//! After the fourth step it does not: that install is suspended, and the next run
//! first takes it back, whatever the registry says now (#5122).
//!
//! What a repair of the per-Machine product does not make good is
//! `DropOlderReplacements`, which an upgrade alone runs: a `roomlerd.exe` that an
//! EARLIER update left for the next boot then goes over the new one, and the updater
//! puts that right at its next check (`held_files`). `RestoreServiceEnvironment` is
//! not repeated either, and nothing is lost: the product this watcher is from keeps
//! the service through its own removal (#5110), and the step writes the same entries
//! over themselves.
//!
//! Everything up to the OS calls is pure and runs in the tests on every OS
//! ([`InstallHost`] is the seam).

use super::{
    INSTALLER_BUDGET, InstallOutcome, InstallStatus, installer_went_through, note_reboot_asked,
    verdict_with_no_exit_code, with_note,
};
use crate::held_files::ANOTHER_INSTALL_RUNS;
use std::time::Duration;

/// The switch: `ROOMLERD_WATCHER_ONLY_OURS=0` brings back the way a stuck install was
/// ENDED before: ten minutes whatever runs, then every `msiexec.exe`. The rest stays as
/// it is now: what an install of ours at work is answered with
/// (`failed_lately::our_install`), the record's two hours, the longer window for a stop
/// that an install makes, and the three hours the staged package is kept. It counts in
/// the watcher's own environment and in the service's `Environment`, like
/// [`super::WATCHER_RELAUNCH_ENV`] (`missing_service::ServiceBefore::every_installer`).
pub const ONLY_OURS_ENV: &str = "ROOMLERD_WATCHER_ONLY_OURS";

/// Anything but `0` keeps the new way: unset is the default.
pub(super) fn only_ours_wanted(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// Every limit of this file in one value, so that a test can hand in short ones.
/// All of it is time in which the computer was awake.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// How long the installer gets at first, and how long from when our service goes
    /// away after that.
    pub(super) away: Duration,
    /// How long it gets in all while our service runs.
    pub(super) in_all: Duration,
    /// How long Windows Installer gets to come to an end by itself after each end
    /// of something. A step that lives through all of it and does nothing hangs.
    pub(super) look: Duration,
    /// How many such looks there are. After each but the last a step can be ended, and
    /// after the last only Windows Installer's own process. One that went by because
    /// somebody held the lock at its end counts too.
    pub(super) looks: u32,
    /// How long an install that is at work gets beside those, all such looks together.
    pub(super) at_work: Duration,
    /// How long other programs' installs are waited for, all the waits together.
    pub(super) others: Duration,
    /// How long the second try is watched, with the once more after a 1618. A client that
    /// was told to end and is slow to go is waited for out of it.
    pub(super) again: Duration,
    /// Between two looks.
    pub(super) poll: Duration,
}

impl Limits {
    /// What an update gets.
    pub(super) const OF_AN_UPDATE: Self = Self {
        away: INSTALLER_BUDGET,
        in_all: Duration::from_secs(45 * 60),
        look: Duration::from_secs(60),
        // Our package has four program steps in an upgrade, each ended in a look of its
        // own where something stops every program of ours, and the helper after them.
        looks: 6,
        at_work: Duration::from_secs(15 * 60),
        others: Duration::from_secs(10 * 60),
        again: Duration::from_secs(20 * 60),
        poll: Duration::from_secs(2),
    };

    /// What a process does at least in one look to count as at work: processor time, or
    /// bytes moved. A second and a megabyte in 60 s, and as much less in a shorter look.
    ///
    /// Both are far under what an install at work does: a look for files in use takes
    /// all the 60 s, and a disk that moves less than 17 KB in a second is no disk. And
    /// both are far over what a process does that waits: one that looks again every few
    /// milliseconds takes some hundredths of a second in a minute.
    pub(super) fn of_a_look_at_work(&self) -> (Duration, u64) {
        let moved = (1 << 20) * self.look.as_millis() / 60_000;
        (self.look / 60, moved as u64)
    }

    /// The longest from the installer's start to the end of the last try, but for
    /// what the starts themselves take.
    #[cfg(test)]
    pub(super) fn longest(&self) -> Duration {
        // One look more for a client that is slow to go, one after Windows Installer's
        // process was ended, and a breath of the same length before the once more. The
        // last look of an install at work begins while something of that time is left. A
        // limit is found out a poll late.
        let polls = self.poll * (self.looks + 9);
        self.in_all
            + self.away
            + self.look * (self.looks + 4)
            + self.at_work
            + self.others
            + self.again
            + polls
            + ENDS_WITHIN * ENDS_AT_MOST
    }
}

/// How long a process that was told to end gets to be gone, before it is
/// [`End::Told`].
pub(super) const ENDS_WITHIN: Duration = Duration::from_secs(5);

/// How many processes can be ended, each with that wait: our client, a step in each
/// look, and Windows Installer's own with what it still had.
#[cfg(test)]
const ENDS_AT_MOST: u32 = 12;

/// Windows Installer's lock, as it stands now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lock {
    /// No install runs.
    Gone,
    /// An install runs, and who asked for it lives.
    Held,
    /// The service has an install whose client is gone.
    Left,
}

/// The run that is waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Run {
    AtWork,
    /// Over, with this exit code. `None`: nobody could read it.
    Over(Option<i32>),
}

/// A process, as the one that is meant: its number and when it was created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Process {
    pub(super) pid: u32,
    /// In 100 ns units since 1601, as `GetProcessTimes` gives it.
    pub(super) created: u64,
    /// The name of its file.
    pub(super) name: String,
    /// How long it has run.
    pub(super) age: Duration,
    /// Its command line. `None`: this process may not read it.
    pub(super) line: Option<String>,
    /// What it has done so far, and for a step what those have that it started. One
    /// entry a process: a sum would shrink with each of them that ends. One whose
    /// numbers cannot be read has none, and so does no work.
    pub(super) did: Vec<Did>,
}

/// What one process has done since it was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Did {
    pub(super) pid: u32,
    pub(super) created: u64,
    /// Processor time, and what the kernel took for it.
    pub(super) cpu: Duration,
    /// Bytes read, written, and moved in any other way.
    pub(super) moved: u64,
}

/// What became of an end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum End {
    /// It runs no longer: it was ended.
    Ended,
    /// Windows took the end, and it was still there [`ENDS_WITHIN`] later. It does
    /// nothing of its own any more, and goes once the system is through with what it had
    /// asked for.
    Told,
    /// It had ended before, or its number is another process's by now.
    WasGone,
    /// It runs on, and why.
    Not(String),
}

/// How the second try runs the package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Again {
    /// As the first one.
    AsBefore,
    /// With every step of a product that is registered already.
    EveryStep,
}

/// What this asks of the computer: `on_windows::Ours`, and a scripted one in the
/// tests.
pub(super) trait InstallHost {
    /// How long this computer has been awake. A lid that was closed is no time an
    /// installer had.
    fn awake(&mut self) -> Duration;
    fn pause(&mut self, how_long: Duration);
    /// Whether our own service runs. `false` for an install that has none.
    fn service_runs(&mut self) -> bool;
    /// The run that is waited for, after at most `wait`.
    fn run(&mut self, wait: Duration) -> Run;
    fn lock(&mut self) -> Lock;
    /// End the client of the run, with what it started.
    fn end_client(&mut self) -> End;
    /// The processes that Windows Installer's service has started for our install
    /// ([`of_our_install`]), each with what it has started, or why that cannot be told.
    fn steps(&mut self) -> Result<Vec<Process>, String>;
    /// Windows Installer's own process, or why it cannot be told.
    fn installers_own(&mut self) -> Result<Process, String>;
    /// End `process`. `with_its_own`: and what it started.
    fn end(&mut self, process: &Process, with_its_own: bool) -> End;
    /// Whether the version this update is for is registered.
    fn registered(&mut self) -> bool;
    /// Start the package again, and say how it runs: not every one can be asked for
    /// every step. It is the run that is waited for from then on.
    fn start_again(&mut self, how: Again) -> Result<Again, String>;
    /// The try that was started ended with 1618, and did nothing.
    fn did_nothing(&mut self);
}

/// The file of every process of Windows Installer: its service's, a client's, and the
/// helper that runs library steps.
pub(super) const INSTALLERS_FILE: &str = "msiexec.exe";

/// Whether the process called `name` is one of Windows Installer's own.
fn is_installers(name: &str) -> bool {
    name.eq_ignore_ascii_case(INSTALLERS_FILE)
}

/// Whether the process called `name`, with this command line, is the helper of an
/// installer's window part: Windows Installer runs the library steps that come before
/// and after the windows in one, as a child of its service, however long the window
/// stands open. Ours has no window part, so such a helper is another program's. A
/// program that a step of ours runs can end its own arguments the same way.
fn helps_a_window(name: &str, line: &str) -> bool {
    is_installers(name) && line.trim_end().ends_with(" C")
}

/// From when on a process can have been started by the one created at `created`. One
/// whose start could not be read (0) has started none: everything is younger than that.
pub(super) fn after(created: u64) -> u64 {
    if created == 0 { u64::MAX } else { created }
}

/// Those of the service's children that belong to an install whose client began at
/// `since`. An older one is what an earlier install left running, and one whose
/// command line cannot be read can be another installer's.
pub(super) fn of_our_install(children: Vec<Process>, since: u64) -> Vec<Process> {
    let another_ones = |child: &Process| match child.line.as_deref() {
        Some(line) => helps_a_window(&child.name, line),
        None => true,
    };
    children
        .into_iter()
        .filter(|child| child.created >= since && !another_ones(child))
        .collect()
}

/// What a process did between two readings of it, by itself and through what it has
/// started.
#[derive(Debug, Default, PartialEq, Eq)]
struct Done {
    cpu: Duration,
    moved: u64,
    /// One of those that it started came or went meanwhile: it goes from one to the
    /// next.
    turned: bool,
}

impl Done {
    fn between(then: &Process, now: &Process) -> Self {
        let is = |a: &Did, b: &Did| (a.pid, a.created) == (b.pid, b.created);
        let its_own = |did: &Did| (did.pid, did.created) == (now.pid, now.created);
        let mut done = Self::default();
        for did in &now.did {
            match then.did.iter().find(|before| is(before, did)) {
                Some(before) => {
                    done.cpu += did.cpu.saturating_sub(before.cpu);
                    done.moved += did.moved.saturating_sub(before.moved);
                }
                None => done.turned |= !its_own(did),
            }
        }
        let mut before = then.did.iter().filter(|before| !its_own(before));
        done.turned |= before.any(|before| !now.did.iter().any(|did| is(did, before)));
        done
    }

    /// Whether that is work ([`Limits::of_a_look_at_work`]).
    fn is_work(&self, limits: &Limits) -> bool {
        let (cpu, moved) = limits.of_a_look_at_work();
        self.turned || self.cpu >= cpu || self.moved >= moved
    }
}

/// Wait for our installer. [`Run::AtWork`]: its time is up. `say` gets what the
/// record should have meanwhile.
pub(super) fn wait(
    host: &mut impl InstallHost,
    limits: &Limits,
    say: &mut impl FnMut(&str),
) -> Run {
    let began = host.awake();
    // Nothing is looked at before the first limit, so a healthy update goes exactly
    // as it always did: each look opens the service, and the removal of an old
    // product can be deleting it.
    if let over @ Run::Over(_) = host.run(limits.away) {
        return over;
    }
    if !host.service_runs() {
        return Run::AtWork;
    }
    say(&format!(
        "the installer is still at work after {}; the service runs meanwhile, so it is waited for, \
         up to {}",
        minutes(limits.away),
        minutes(limits.in_all)
    ));
    // When the service was last seen running.
    let mut seen = host.awake();
    loop {
        if let over @ Run::Over(_) = host.run(limits.poll) {
            return over;
        }
        let now = host.awake();
        if host.service_runs() {
            seen = now;
            if now.saturating_sub(began) >= limits.in_all {
                return Run::AtWork;
            }
        } else if now.saturating_sub(seen) >= limits.away {
            return Run::AtWork;
        }
    }
}

/// How the recovery ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Came {
    /// Windows Installer had finished our install by itself: there is nothing to run
    /// again.
    ThroughAlone,
    /// The last try is over.
    To(Run),
    /// The package was not run again, and why.
    NotAgain(String),
}

/// What [`recover`] did and came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Recovered {
    pub(super) came: Came,
    /// What was ended, and what was not, in the record's words.
    pub(super) story: Vec<String>,
    /// The second try was not over in its time either, and was left at work (#5125).
    pub(super) stuck_twice: bool,
}

/// What is left of the limits that several waits share.
struct Left {
    at_work: Duration,
    others: Duration,
    again: Duration,
}

/// The story so far, which the record gets after every step: a watcher that is ended
/// in the middle leaves it.
struct Story<'a, S: FnMut(&str)> {
    told: Vec<String>,
    say: &'a mut S,
}

impl<S: FnMut(&str)> Story<'_, S> {
    fn add(&mut self, line: String) {
        tracing::warn!(step = %line, "a stuck install of ours");
        self.told.push(line);
        (self.say)(&self.told.join("; "));
    }

    fn ends(self, came: Came, stuck_twice: bool) -> Recovered {
        Recovered {
            came,
            story: self.told,
            stuck_twice,
        }
    }
}

/// How [`free`] left Windows Installer.
struct Freed {
    /// Our first try is over: finished, or taken back. Not where the service itself
    /// was ended, or where nothing could be or was.
    over: bool,
    /// A step of it was ended, so Windows may have gone on without what it does.
    cut: bool,
}

/// What to do once [`wait`] has given our installer up: end what hangs, and only
/// that, then run the package once more.
pub(super) fn recover(
    host: &mut impl InstallHost,
    limits: &Limits,
    say: &mut impl FnMut(&str),
) -> Recovered {
    let mut left = Left {
        at_work: limits.at_work,
        others: limits.others,
        again: limits.again,
    };
    let mut story = Story {
        told: Vec::new(),
        say,
    };
    // It can have come to its end between the last look and now.
    if let over @ Run::Over(_) = host.run(Duration::ZERO) {
        return story.ends(Came::To(over), false);
    }
    let (stays, told) = match host.end_client() {
        End::Ended | End::WasGone => (None, false),
        // It goes, and until it has the lock says nothing of whose install runs.
        End::Told => match host.run(limits.look) {
            Run::Over(_) => (None, true),
            Run::AtWork => (
                Some(format!("still there {} later", minutes(limits.look))),
                true,
            ),
        },
        End::Not(why) => (Some(why), false),
    };
    if let Some(why) = stays {
        // Then none of the rest can be ended either, and a second try would end with
        // 1618 at once, on an attended computer after a prompt.
        story.add(format!(
            "the installer could not be ended ({why}), so nothing was; it was waited for"
        ));
        let came = run_to_its_end(host, limits, &mut left.again);
        // One that was told to end leaves with the code it was told to end with, and that
        // says nothing of the install. What follows looks, as if it had gone at once.
        if came == Run::AtWork || !told {
            return story.ends(Came::To(came), false);
        }
        story.add("it went after all".to_string());
    } else {
        story.add("the installer that was waited for was ended".to_string());
    }

    let freed = free(host, limits, &mut left, &mut story);
    if freed.over && !freed.cut && host.registered() {
        story.add("Windows Installer had finished the install by itself".to_string());
        return story.ends(Came::ThroughAlone, false);
    }
    if !gone_within(host, limits, &mut left.others) {
        let why = if freed.over {
            "another program's install was still at work"
        } else {
            "Windows Installer was still at work on the first try, which could not be ended"
        };
        return story.ends(Came::NotAgain(why.to_string()), false);
    }
    let mut how = if freed.over && freed.cut && host.registered() {
        story.add(
            "Windows Installer went on without that step and registered the new version"
                .to_string(),
        );
        Again::EveryStep
    } else {
        Again::AsBefore
    };
    let mut came = Came::NotAgain(String::new());
    for once_more in [false, true] {
        if once_more {
            if !gone_within(host, limits, &mut left.others) {
                break;
            }
            // What kept it from starting gets a moment as well.
            if matches!(came, Came::NotAgain(_)) {
                host.pause(limits.look);
            }
        }
        came = match host.start_again(how) {
            Err(why) => {
                story.add(format!("the second try did not start ({why})"));
                how = Again::AsBefore;
                Came::NotAgain(why)
            }
            Ok(ran) => {
                story.add(
                    match ran {
                        Again::AsBefore => "the package was run again",
                        Again::EveryStep => "the package was run again, with every step of it",
                    }
                    .to_string(),
                );
                match run_to_its_end(host, limits, &mut left.again) {
                    Run::AtWork => return story.ends(Came::To(Run::AtWork), true),
                    Run::Over(Some(ANOTHER_INSTALL_RUNS)) => {
                        host.did_nothing();
                        Came::To(Run::Over(Some(ANOTHER_INSTALL_RUNS)))
                    }
                    over => return story.ends(Came::To(over), false),
                }
            }
        };
    }
    story.ends(came, false)
}

/// What a look at the lock came to.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    Gone,
    /// Another program's install was at work all the time that is given to those.
    Theirs,
    /// There and not held, for a whole [`Limits::look`].
    Hangs,
}

/// Look at the lock until it is gone, or until it has been there and not held for
/// [`Limits::look`] in all. While somebody holds it, an install of theirs is at work,
/// or their `msiexec` is about to end with 1618: both are waited out.
fn look(host: &mut impl InstallHost, limits: &Limits, others: &mut Duration) -> Look {
    let mut hung = Duration::ZERO;
    loop {
        let from = host.awake();
        let lock = host.lock();
        match lock {
            Lock::Gone => return Look::Gone,
            Lock::Held if others.is_zero() => return Look::Theirs,
            Lock::Left if hung >= limits.look => return Look::Hangs,
            Lock::Held | Lock::Left => host.pause(limits.poll),
        }
        let took = host.awake().saturating_sub(from);
        if lock == Lock::Held {
            *others = others.saturating_sub(took);
        } else {
            hung += took;
        }
    }
}

/// Have Windows Installer let go of our first try, whose client is gone.
fn free(
    host: &mut impl InstallHost,
    limits: &Limits,
    left: &mut Left,
    story: &mut Story<'_, impl FnMut(&str)>,
) -> Freed {
    let (mut cut, mut looks) = (false, 0);
    // Those that were told to end, and were still there then.
    let mut told: Vec<Process> = Vec::new();
    let (mut said_theirs, mut said_at_work, mut said_stuck) = (false, false, false);
    loop {
        let (first, own_first) = (host.steps().unwrap_or_default(), host.installers_own());
        let (from, before) = (host.awake(), left.others);
        let seen = look(host, limits, &mut left.others);
        let theirs = before.saturating_sub(left.others);
        let ours = host.awake().saturating_sub(from).saturating_sub(theirs);
        if !theirs.is_zero() && !std::mem::replace(&mut said_theirs, true) {
            story.add(
                "another program's install was at work then: nothing of it was ended, and it was \
                 waited for"
                    .to_string(),
            );
        }
        if seen != Look::Hangs {
            return Freed { over: true, cut };
        }
        let steps = host.steps().unwrap_or_else(|why| {
            story.add(format!("its steps could not be read ({why})"));
            Vec::new()
        });
        let own = host.installers_own();
        let same = |a: &Process, b: &Process| (a.pid, a.created) == (b.pid, b.created);
        // There for the whole look, each with what it was like before it.
        let stayed: Vec<(&Process, &Process)> = steps
            .iter()
            .filter_map(|now| Some((first.iter().find(|then| same(then, now))?, now)))
            .collect();
        // One that came during the look, or went by itself, shows an install at work.
        let moved = stayed.len() < steps.len() || stayed.len() < first.len();
        let own_did = match (&own_first, &own) {
            (Ok(then), Ok(now)) if same(then, now) => Done::between(then, now),
            _ => Done::default(),
        };
        let did: Vec<Done> = stayed
            .iter()
            .map(|(then, now)| Done::between(then, now))
            .collect();
        tracing::info!(
            took_secs = ours.as_secs(),
            moved_on = moved,
            steps = ?stayed.iter().map(|(_, now)| (now.pid, &now.name)).zip(&did).collect::<Vec<_>>(),
            installer = ?own_did,
            "a stuck install: what it did in this look"
        );
        if moved || did.iter().chain([&own_did]).any(|did| did.is_work(limits)) {
            if !left.at_work.is_zero() {
                left.at_work = left.at_work.saturating_sub(ours);
                if !std::mem::replace(&mut said_at_work, true) {
                    story.add(format!(
                        "our install was still at work, so it was given more time, up to {}",
                        minutes(limits.at_work)
                    ));
                }
                continue;
            }
            if !std::mem::replace(&mut said_stuck, true) {
                story.add(format!(
                    "it was at work for {} more and came to no end, which counts as stuck",
                    minutes(limits.at_work)
                ));
            }
        }
        looks += 1;
        // Windows Installer waits for the program. The helper of the library steps beside
        // it is idle, and its end would take steps that are still to come.
        let (helpers, programs): (Vec<&Process>, Vec<&Process>) = stayed
            .iter()
            .map(|(_, now)| *now)
            .partition(|step| is_installers(&step.name));
        let hang = if programs.is_empty() {
            helpers
        } else {
            programs
        };
        let mut ended = false;
        // The last look ends none: what one end came to is always looked at, before the
        // service's own process is ended.
        for step in hang.into_iter().filter(|_| looks < limits.looks) {
            // Told in an earlier look, and still there: it does not go for being told again.
            if told.iter().any(|before| same(before, step)) {
                continue;
            }
            match host.end(step, true) {
                End::Ended => {
                    (cut, ended) = (true, true);
                    story.add(format!(
                        "a step of it that hung was cut short ({}, after {})",
                        step.name,
                        minutes(step.age)
                    ));
                }
                End::Told => {
                    (cut, ended) = (true, true);
                    story.add(format!(
                        "a step of it that hung was told to end ({}, after {}), and was still \
                         there {} later",
                        step.name,
                        minutes(step.age),
                        minutes(ENDS_WITHIN)
                    ));
                    told.push(step.clone());
                }
                End::WasGone => ended = true,
                End::Not(why) => story.add(format!(
                    "a step of it that hung could not be ended ({}: {why})",
                    step.name
                )),
            }
        }
        if ended {
            continue;
        }
        return match end_the_installers_own(host, limits, own, left, story) {
            Own::Over => Freed { over: true, cut },
            Own::NotOver => Freed { over: false, cut },
            Own::Held if looks < limits.looks => continue,
            Own::Held => {
                story.add(
                    "Windows Installer's process was not ended: another installer had just begun \
                     each time"
                        .to_string(),
                );
                Freed { over: false, cut }
            }
        };
    }
}

/// What the last step came to.
#[derive(Debug, PartialEq, Eq)]
enum Own {
    /// The lock went away by itself after all, and nothing was ended: ours is over.
    Over,
    /// Somebody held it, and nothing was ended. That says nothing of ours: it can be
    /// theirs, which got in once ours was over, or the client of one that ends with 1618
    /// in a moment because ours hangs on. Another look tells which.
    Held,
    /// The process was ended, or could not be.
    NotOver,
}

/// The last step, for what hangs inside Windows Installer's own process, and for what
/// hangs on after every step was ended.
fn end_the_installers_own(
    host: &mut impl InstallHost,
    limits: &Limits,
    own: Result<Process, String>,
    left: &mut Left,
    story: &mut Story<'_, impl FnMut(&str)>,
) -> Own {
    let own = match own {
        Ok(own) => own,
        Err(why) => {
            story.add(format!("Windows Installer's process is not known ({why})"));
            return Own::NotOver;
        }
    };
    let steps = host.steps().unwrap_or_default();
    // Asked last of all, right before the end.
    match host.lock() {
        Lock::Gone => return Own::Over,
        Lock::Held => return Own::Held,
        Lock::Left => {}
    }
    const THEIRS: &str =
        "an installer of another program that was open then has to be started again";
    let end = host.end(&own, false);
    match &end {
        End::Ended => story.add(format!(
            "Windows Installer itself hung on it, and its process was ended: {THEIRS}"
        )),
        End::Told => story.add(format!(
            "Windows Installer itself hung on it, and its process was told to end and was still \
             there {} later: {THEIRS}",
            minutes(ENDS_WITHIN)
        )),
        End::WasGone => {}
        End::Not(why) => story.add(format!("Windows Installer's process was not ended ({why})")),
    }
    if matches!(end, End::Ended | End::Told) {
        // What it had started for ours goes on without it otherwise.
        for step in &steps {
            let _ = host.end(step, true);
        }
    }
    let _ = look(host, limits, &mut left.others);
    Own::NotOver
}

/// Whether no install runs, now or within what is `left` for other programs' installs.
fn gone_within(host: &mut impl InstallHost, limits: &Limits, left: &mut Duration) -> bool {
    loop {
        let from = host.awake();
        if host.lock() == Lock::Gone {
            return true;
        }
        if left.is_zero() {
            return false;
        }
        host.pause(limits.poll);
        *left = left.saturating_sub(host.awake().saturating_sub(from));
    }
}

/// Watch the run to its end, for what is `left`, and end nothing.
fn run_to_its_end(host: &mut impl InstallHost, limits: &Limits, left: &mut Duration) -> Run {
    loop {
        let from = host.awake();
        if let over @ Run::Over(_) = host.run(limits.poll.min(*left)) {
            *left = left.saturating_sub(host.awake().saturating_sub(from));
            return over;
        }
        *left = left.saturating_sub(host.awake().saturating_sub(from));
        if left.is_zero() {
            return Run::AtWork;
        }
    }
}

/// Put what the recovery came to into the record. `verify` looks at the program that
/// is installed now and writes what it found.
pub(super) fn verdict(
    outcome: &mut InstallOutcome,
    recovered: &Recovered,
    verify: impl FnOnce(&mut InstallOutcome),
) {
    outcome.installer_exit_code = None;
    match &recovered.came {
        // Nobody read an exit code: the client that would have had it was ended.
        Came::ThroughAlone => verify(outcome),
        Came::To(Run::Over(None)) => {
            verify(outcome);
            verdict_with_no_exit_code(outcome);
        }
        Came::To(Run::Over(Some(code))) => {
            outcome.installer_exit_code = Some(*code);
            if installer_went_through(*code) {
                verify(outcome);
                note_reboot_asked(outcome, *code);
            } else {
                outcome.status = InstallStatus::InstallerFailed;
                outcome.note = format!("the installer exited with {code}");
            }
        }
        Came::To(Run::AtWork) => {
            outcome.status = InstallStatus::Timeout;
            outcome.note = "it was not over in its time either, and was left at work".to_string();
        }
        Came::NotAgain(why) => {
            outcome.status = InstallStatus::Timeout;
            outcome.note = format!("the package was not run again: {why}");
        }
    }
    if !recovered.story.is_empty() {
        outcome.note = with_note(&recovered.story.join("; "), &outcome.note);
    }
}

/// A time in the record's words.
pub(super) fn minutes(time: Duration) -> String {
    match time.as_secs() {
        secs if secs < 120 => format!("{secs} s"),
        secs => format!("{} min", secs / 60),
    }
}

#[cfg(target_os = "windows")]
pub(super) use on_windows::Ours;
#[cfg(target_os = "windows")]
mod on_windows;

#[cfg(test)]
#[path = "stuck_install_tests.rs"]
mod tests;
