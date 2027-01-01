// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — when a failed update's rollback has turned SystemContext off, and
//! when it is somebody else's doing, on a scripted host with a virtual clock.

use super::super::missing_service::Tried;
use super::super::{NotDone, ServiceHandle, ServiceLook, ServiceVerdict, failed_lately};
use super::*;
use crate::updater::STARTUP_UPDATE_COOLDOWN;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const EXE: &str = r"C:\Program Files\Roomler\roomlerd.exe";
/// The watcher starts, and the rollback turns the switch off, in unix seconds.
const STARTED: u64 = 1_800_000_000;
const ROLLED_BACK: i64 = 1_800_000_090;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The service with SystemContext on or off.
fn with(state: Before, on: bool) -> ServiceBefore {
    let switch = ("ROOMLERD_ENABLE_SYSTEM_SWAP".to_string(), "1".to_string());
    let kept = ("ROOMLERD_SFTP_AS_USER".to_string(), "0".to_string());
    let entries = if on { vec![switch, kept] } else { vec![kept] };
    ServiceBefore::new(state, Some(entries))
}

fn off_at(at_unix: i64) -> Recorded {
    Recorded::Is(Some(LastSwitch {
        turned_off: true,
        at_unix,
    }))
}

/// The record `watch` has written when it asks whether a rollback ran.
fn verdict(status: InstallStatus, installer_exit_code: Option<i32>) -> InstallOutcome {
    InstallOutcome {
        installer_pid: 1,
        installer_path: r"C:\staging\roomlerd.msi".to_string(),
        expected_version: "agent-v0.4.300".to_string(),
        started_unix: STARTED,
        finished_unix: Some(STARTED + 92),
        installer_exit_code,
        new_binary_path: None,
        new_binary_version: None,
        status,
        note: String::new(),
        daemon: None,
        watcher: None,
        missing_service: None,
    }
}

fn rolled_back() -> FailedInstall {
    FailedInstall {
        before: with(Before::Registered, true),
        started_unix: STARTED,
        ended_unix: Some(STARTED + 92),
        last_switch: off_at(ROLLED_BACK),
    }
}

/// A device after a failed install whose rollback left the service registered
/// and SystemContext off.
struct Host {
    clock: Rc<Cell<Duration>>,
    now: ServiceBefore,
    last_switch: Recorded,
    installer_until: Duration,
    /// What a person, or another installer, leaves at an instant.
    later: Option<(Duration, ServiceBefore, Recorded)>,
    exe: bool,
    /// Until when another program has the installed binary open, and the record
    /// of the last switch.
    exe_in_use_until: Duration,
    record_in_use_until: Duration,
    enable: Result<(), String>,
    /// How long that takes, until the service runs again.
    enable_takes: Duration,
    did: Vec<String>,
}

impl Host {
    fn rolled_back() -> Self {
        Self {
            clock: Rc::default(),
            now: with(Before::Registered, false),
            last_switch: off_at(ROLLED_BACK),
            installer_until: Duration::ZERO,
            later: None,
            exe: true,
            exe_in_use_until: Duration::ZERO,
            record_in_use_until: Duration::ZERO,
            enable: Ok(()),
            enable_takes: Duration::ZERO,
            did: Vec::new(),
        }
    }

    fn pass(&mut self) {
        if let Some((_, now, last)) = self.later.take_if(|(at, ..)| *at <= self.clock.get()) {
            self.now = now;
            self.last_switch = last;
        }
    }

    /// Whether what is in use `until` then is free within one ask of 5 s.
    fn free(&mut self, until: Duration) -> bool {
        let left = until.saturating_sub(self.clock.get());
        self.clock.set(self.clock.get() + left.min(secs(5)));
        left <= secs(5)
    }
}

impl ServiceHandle for Host {
    fn look(&mut self) -> ServiceLook {
        ServiceLook::Running
    }

    fn start(&mut self) -> Result<(), u32> {
        self.did.push("start".to_string());
        Ok(())
    }
}

impl RegisterHandle for Host {
    fn installer_running(&mut self) -> bool {
        self.clock.get() < self.installer_until
    }

    fn may_create(&mut self) -> Result<(), u32> {
        Ok(())
    }

    fn installed_exe(&mut self) -> Option<PathBuf> {
        self.exe.then(|| PathBuf::from(EXE))
    }

    fn register(&mut self, _exe: &Path) -> Tried {
        unreachable!("the service is there")
    }

    fn restore_environment(&mut self, _entries: &[(String, String)]) -> Result<(), String> {
        unreachable!("its Environment is there")
    }

    fn enable_system_context(&mut self, exe: &Path) -> Result<(), NotDone> {
        if !self.free(self.exe_in_use_until) {
            return Err(NotDone {
                in_use: true,
                why: "not started".to_string(),
            });
        }
        self.did.push(format!("enable {}", exe.display()));
        self.clock.set(self.clock.get() + self.enable_takes);
        self.enable.clone().map_err(NotDone::from)
    }
}

impl ModeHandle for Host {
    fn service_now(&mut self) -> ServiceBefore {
        self.pass();
        self.now.clone()
    }

    fn last_switch(&mut self) -> Recorded {
        if !self.free(self.record_in_use_until) {
            return Recorded::InUse;
        }
        self.pass();
        self.last_switch.clone()
    }
}

fn run_with(
    host: &mut Host,
    wanted: bool,
    failed: &FailedInstall,
) -> (Option<ServiceSettle>, String) {
    let (clock, tick) = (host.clock.clone(), host.clock.clone());
    let mut said = Vec::new();
    let settle = put_the_mode_back(
        "Roomler",
        host,
        wanted,
        failed,
        || clock.get(),
        |d| tick.set(tick.get() + d),
        |s| said.extend(s),
    );
    (settle, said.join("; "))
}

fn run(host: &mut Host) -> (Option<ServiceSettle>, String) {
    run_with(host, true, &rolled_back())
}

/// The rollback turned it off: the product's own verb turns it on again, and the
/// service is settled once more.
#[test]
fn a_mode_the_rollback_turned_off_is_turned_on_again() {
    let mut host = Host::rolled_back();
    let (settle, said) = run(&mut host);
    assert_eq!(host.did, [format!("enable {EXE}")]);
    assert_eq!(settle.unwrap().verdict, ServiceVerdict::Running);
    assert_eq!(
        said,
        "SystemContext was on before the install, and the install's rollback turned it off; \
         enable-system-context: done"
    );

    // The verb's own error is in the record, and the service is settled then too.
    let mut host = Host::rolled_back();
    host.enable = Err("exit 1: restarting Roomler".to_string());
    let (settle, said) = run(&mut host);
    assert!(settle.is_some());
    assert!(
        said.ends_with("enable-system-context: exit 1: restarting Roomler"),
        "{said}"
    );
}

/// `watch` asks for the mode only after a per-Machine install that failed with
/// 1603 and had SystemContext on before it, and reads the record of the last
/// switch only then. An msiexec that would not start, or whose exit nobody read,
/// rolled nothing back, and what a `Timeout` did nobody knows.
#[test]
fn only_an_install_that_ended_with_1603_was_rolled_back() {
    use InstallStatus::*;
    let on = || Some(with(Before::Registered, true));
    let found = rolled_back_install(true, &verdict(InstallerFailed, Some(1603)), on(), || {
        off_at(ROLLED_BACK)
    })
    .unwrap();
    assert_eq!(found.before, with(Before::Registered, true));
    assert_eq!(found.started_unix, STARTED);
    assert_eq!(found.last_switch, off_at(ROLLED_BACK));

    for (per_machine, status, exit, before) in [
        // Another install runs, the person said no, a policy forbids it.
        (true, InstallerFailed, Some(1618), on()),
        (true, InstallerFailed, Some(1602), on()),
        (true, InstallerFailed, Some(1625), on()),
        // Gone before its exit could be read.
        (true, InstallerFailed, None, on()),
        // Given up on. It has no exit code today, and would not count with one.
        (true, Timeout, None, on()),
        (true, Timeout, Some(1603), on()),
        (true, SucceededVerified, Some(0), on()),
        (true, SucceededUnverified, Some(3010), on()),
        (false, InstallerFailed, Some(1603), on()),
        (
            true,
            InstallerFailed,
            Some(1603),
            Some(with(Before::Registered, false)),
        ),
        (
            true,
            InstallerFailed,
            Some(1603),
            Some(ServiceBefore::new(Before::Registered, None)),
        ),
        (true, InstallerFailed, Some(1603), None),
    ] {
        let case = format!("{per_machine} {status:?} {exit:?} {before:?}");
        let asked = Cell::new(false);
        let found = rolled_back_install(per_machine, &verdict(status, exit), before, || {
            asked.set(true);
            off_at(ROLLED_BACK)
        });
        assert!(found.is_none(), "{case}");
        assert!(!asked.get(), "{case}: the record was read");
    }
}

/// The verb restarts the service, and the worker that comes up reads when the
/// record was last written (`failed_lately`): it is written right before the
/// verb. A step that failed only after 120 s, a rollback that took 240 s more, a
/// settle and a wait for another installer at their longest, a restart of 240 s.
/// By then the installer's end is further back than the cooldown, and so is the
/// marker from before its start.
#[test]
fn the_worker_the_verb_starts_finds_the_record_just_written() {
    let ended = STARTED + 120 + 240 + 2;
    let mut host = Host::rolled_back();
    host.clock.set(secs(120)); // the first settle
    host.installer_until = secs(120 + 179);
    host.enable_takes = secs(240);
    let failed = FailedInstall {
        last_switch: off_at(i64::try_from(STARTED).unwrap() + 130),
        ..rolled_back()
    };
    host.last_switch = failed.last_switch.clone();

    let written = RefCell::new(Vec::new());
    let (clock, tick) = (host.clock.clone(), host.clock.clone());
    let settle = put_the_mode_back(
        "Roomler",
        &mut host,
        true,
        &failed,
        || clock.get(),
        |d| tick.set(tick.get() + d),
        |_| written.borrow_mut().push(ended + clock.get().as_secs()),
    );
    assert_eq!(settle.unwrap().verdict, ServiceVerdict::Running);

    let written = written.into_inner();
    let [before_the_verb, after_it] = written[..] else {
        panic!("{written:?}");
    };
    let up = after_it;
    assert_eq!(up - before_the_verb, 240);

    let record = InstallOutcome {
        finished_unix: Some(ended),
        ..verdict(InstallStatus::InstallerFailed, Some(1603))
    };
    let cooldown = STARTUP_UPDATE_COOLDOWN;
    assert!(up - STARTED >= cooldown.as_secs(), "the marker's age");
    assert!(up - ended >= cooldown.as_secs(), "the installer's end");
    assert!(failed_lately::holds(
        &record,
        before_the_verb,
        up,
        cooldown,
        || false
    ));
}

/// What was not on before the install, or was not read, is not turned on, and
/// neither is anything with the off switch set. Nothing is said: there is
/// nothing to say.
#[test]
fn a_mode_that_was_not_known_to_be_on_is_left() {
    let registered = |environment| ServiceBefore::new(Before::Registered, environment);
    let mut turned_off = with(Before::Registered, true);
    turned_off.turned_off = true;
    for (before, wanted) in [
        (with(Before::Registered, false), true),
        (registered(None), true),
        (with(Before::Disabled, true), true),
        (with(Before::Unreadable, true), true),
        (turned_off, true),
        (with(Before::Registered, true), false),
    ] {
        let mut host = Host::rolled_back();
        let failed = FailedInstall {
            before,
            ..rolled_back()
        };
        let (settle, said) = run_with(&mut host, wanted, &failed);
        let before = failed.before;
        assert!(settle.is_none() && host.did.is_empty(), "{before:?}");
        assert_eq!(said, "", "{before:?}");
    }
}

/// An install that failed before it touched the service left the mode on. There
/// is nothing to wait for then, whatever Windows Installer does.
#[test]
fn a_mode_that_is_still_on_is_not_touched() {
    let mut host = Host::rolled_back();
    host.now = with(Before::Registered, true);
    host.installer_until = secs(100);
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert_eq!(said, "");
    assert_eq!(host.clock.get(), Duration::ZERO, "it waited");
}

/// The record is to the second. A `disable-system-context` in the second the
/// watcher started came after the updater had read the mode, and counts.
#[test]
fn a_switch_in_the_second_the_watcher_started_counts() {
    let at_the_start = off_at(i64::try_from(STARTED).unwrap());
    let mut host = Host::rolled_back();
    host.last_switch = at_the_start.clone();
    let failed = FailedInstall {
        last_switch: at_the_start,
        ..rolled_back()
    };
    let (settle, _) = run_with(&mut host, true, &failed);
    assert!(settle.is_some());
    assert_eq!(host.did, [format!("enable {EXE}")]);
}

/// A person turned it off after the install had ended, while the watcher settled
/// the service: the record is no longer the one the rollback left.
#[test]
fn a_mode_a_person_turned_off_after_the_install_is_left() {
    let mut host = Host::rolled_back();
    host.last_switch = off_at(ROLLED_BACK + 7);
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert!(said.contains("switched again after the install"), "{said}");
}

/// Off, and no `disable-system-context` of this install's in the record: one
/// from before it, an enable, or no record. Whoever did it, not the rollback, and
/// no wait for Windows Installer would change that.
#[test]
fn a_mode_no_rollback_turned_off_is_left() {
    let before_the_install = i64::try_from(STARTED).unwrap() - 1;
    let on = Recorded::Is(Some(LastSwitch {
        turned_off: false,
        at_unix: ROLLED_BACK,
    }));
    for last_switch in [off_at(before_the_install), on, Recorded::Is(None)] {
        let mut host = Host::rolled_back();
        host.last_switch = last_switch.clone();
        host.installer_until = secs(100);
        let failed = FailedInstall {
            last_switch,
            ..rolled_back()
        };
        let (settle, said) = run_with(&mut host, true, &failed);
        assert!(settle.is_none() && host.did.is_empty());
        assert!(said.contains("not this install's rollback"), "{said}");
        assert_eq!(host.clock.get(), Duration::ZERO, "it waited");
    }
}

/// Another installer at work is waited for, and what it leaves is looked at
/// again; one that never ends leaves the mode as it is.
#[test]
fn another_installer_is_waited_for_and_what_it_leaves_counts() {
    // It turned SystemContext off itself.
    let mut host = Host::rolled_back();
    host.installer_until = secs(30);
    host.later = Some((
        secs(20),
        with(Before::Registered, false),
        off_at(ROLLED_BACK + 30),
    ));
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert!(said.contains("switched again after the install"), "{said}");

    // It turned it on, or removed the service.
    for (now, says) in [
        (with(Before::Registered, true), ""),
        (ServiceBefore::new(Before::Absent, None), "not registered"),
        (with(Before::Disabled, false), "disabled now"),
        (
            ServiceBefore::new(Before::Registered, None),
            "could not be read",
        ),
    ] {
        let mut host = Host::rolled_back();
        host.installer_until = secs(30);
        host.later = Some((secs(20), now, off_at(ROLLED_BACK)));
        let (settle, said) = run(&mut host);
        assert!(settle.is_none() && host.did.is_empty(), "{said}");
        assert!(said.contains(says), "{said}");
        assert_eq!(said.is_empty(), says.is_empty(), "{said}");
    }

    let mut host = Host::rolled_back();
    host.installer_until = secs(100_000);
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert!(said.contains("still ran 180 s later"), "{said}");
}

/// The binary in use has not been asked for anything yet: it is asked again, and
/// the record is written again right before that.
#[test]
fn the_mode_is_turned_on_once_the_binary_is_free() {
    let mut host = Host::rolled_back();
    host.exe_in_use_until = secs(200);
    let (clock, tick) = (host.clock.clone(), host.clock.clone());
    let (mut said, mut written) = (Vec::new(), Vec::new());
    let settle = put_the_mode_back(
        "Roomler",
        &mut host,
        true,
        &rolled_back(),
        || clock.get(),
        |d| tick.set(tick.get() + d),
        |s| {
            said.extend(s);
            written.push(clock.get());
        },
    );
    assert_eq!(settle.unwrap().verdict, ServiceVerdict::Running);
    assert_eq!(host.did, [format!("enable {EXE}")]);
    let said = said.join("; ");
    assert_eq!(said.matches("not started").count(), 1, "{said}");
    assert!(said.ends_with("enable-system-context: done"), "{said}");
    // The last but one, for the last is what came of it.
    let before_the_verb = written[written.len() - 2];
    assert!(before_the_verb >= secs(190), "{written:?}");
}

/// In use for good: the mode stays as it is, and the record says so.
#[test]
fn a_mode_whose_binary_stays_in_use_is_left_and_that_is_said() {
    let mut host = Host::rolled_back();
    host.exe_in_use_until = secs(100_000);
    let (settle, said) = run(&mut host);
    assert!(settle.is_some() && host.did.is_empty());
    assert!(said.contains("not asked for any longer"), "{said}");
    assert!(host.clock.get() <= secs(330), "{:?}", host.clock.get());
}

/// What a person does while the binary is in use counts.
#[test]
fn a_mode_a_person_turned_off_while_the_binary_was_in_use_is_left() {
    let mut host = Host::rolled_back();
    host.exe_in_use_until = secs(100);
    host.later = Some((
        secs(50),
        with(Before::Registered, false),
        off_at(ROLLED_BACK + 200),
    ));
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert!(said.contains("switched again after the install"), "{said}");
}

/// The record of the last switch was in use when the verdict was known: it is
/// asked for again. A switch from before the installer's end is the rollback's
/// still, and a later one is a person's.
#[test]
fn a_record_in_use_at_the_verdict_is_read_when_it_is_free() {
    for (switched_at, turned_on) in [(ROLLED_BACK, true), (ROLLED_BACK + 3, false)] {
        let mut host = Host::rolled_back();
        host.last_switch = off_at(switched_at);
        host.record_in_use_until = secs(100);
        let failed = FailedInstall {
            last_switch: Recorded::InUse,
            ..rolled_back()
        };
        let (settle, said) = run_with(&mut host, true, &failed);
        assert_eq!(settle.is_some(), turned_on, "{said}");
        assert_eq!(host.did.len(), usize::from(turned_on), "{said}");
        let left = said.contains("not this install's rollback");
        assert_eq!(left, !turned_on, "{said}");
    }
}

/// It is in use at the end: nobody knows whether the mode was switched again, so
/// it is asked for, and left where that stays so.
#[test]
fn a_record_in_use_at_the_end_is_asked_for_again() {
    let mut host = Host::rolled_back();
    host.record_in_use_until = secs(100);
    let (settle, said) = run(&mut host);
    assert!(settle.is_some(), "{said}");
    assert_eq!(host.did, [format!("enable {EXE}")]);

    for last_switch in [Recorded::InUse, off_at(ROLLED_BACK)] {
        let mut host = Host::rolled_back();
        host.record_in_use_until = secs(100_000);
        let failed = FailedInstall {
            last_switch,
            ..rolled_back()
        };
        let (settle, said) = run_with(&mut host, true, &failed);
        assert!(settle.is_none() && host.did.is_empty());
        assert!(said.contains("is left as it is"), "{said}");
        assert!(said.contains("in use"), "{said}");
        assert!(host.clock.get() <= secs(330), "{:?}", host.clock.get());
    }
}

/// Uninstalled meanwhile: there is no verb to run.
#[test]
fn a_product_that_is_gone_is_left() {
    let mut host = Host::rolled_back();
    host.exe = false;
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert!(said.contains("roomlerd.exe is not there"), "{said}");
}
