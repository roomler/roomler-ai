// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — when a failed update's rollback has turned SystemContext off, and
//! when it is somebody else's doing, on a scripted host with a virtual clock.

use super::super::missing_service::Tried;
use super::super::{ServiceHandle, ServiceLook, ServiceVerdict};
use super::*;
use std::cell::Cell;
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

fn off_at(at_unix: i64) -> Option<LastSwitch> {
    Some(LastSwitch {
        turned_off: true,
        at_unix,
    })
}

fn rolled_back() -> FailedInstall {
    FailedInstall {
        before: with(Before::Registered, true),
        started_unix: STARTED,
        last_switch: off_at(ROLLED_BACK),
    }
}

/// A device after a failed install whose rollback left the service registered
/// and SystemContext off.
struct Host {
    clock: Rc<Cell<Duration>>,
    now: ServiceBefore,
    last_switch: Option<LastSwitch>,
    installer_until: Duration,
    /// What a person, or another installer, leaves at an instant.
    later: Option<(Duration, ServiceBefore, Option<LastSwitch>)>,
    exe: bool,
    enable: Result<(), String>,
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
            enable: Ok(()),
            did: Vec::new(),
        }
    }

    fn pass(&mut self) {
        if let Some((_, now, last)) = self.later.take_if(|(at, ..)| *at <= self.clock.get()) {
            self.now = now;
            self.last_switch = last;
        }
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

    fn enable_system_context(&mut self, exe: &Path) -> Result<(), String> {
        self.did.push(format!("enable {}", exe.display()));
        self.enable.clone()
    }
}

impl ModeHandle for Host {
    fn service_now(&mut self) -> ServiceBefore {
        self.pass();
        self.now.clone()
    }

    fn last_switch(&mut self) -> Option<LastSwitch> {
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
        |s| said.push(s.to_string()),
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

/// An install that failed before it touched the service left the mode on.
#[test]
fn a_mode_that_is_still_on_is_not_touched() {
    let mut host = Host::rolled_back();
    host.now = with(Before::Registered, true);
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert_eq!(said, "");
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
/// from before it, an enable, or no record. Whoever did it, not the rollback.
#[test]
fn a_mode_no_rollback_turned_off_is_left() {
    let before_the_install = i64::try_from(STARTED).unwrap() - 1;
    let on = Some(LastSwitch {
        turned_off: false,
        at_unix: ROLLED_BACK,
    });
    for last_switch in [off_at(before_the_install), on, None] {
        let mut host = Host::rolled_back();
        host.last_switch = last_switch.clone();
        let failed = FailedInstall {
            last_switch,
            ..rolled_back()
        };
        let (settle, said) = run_with(&mut host, true, &failed);
        assert!(settle.is_none() && host.did.is_empty());
        assert!(said.contains("not by this install's rollback"), "{said}");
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

/// Uninstalled meanwhile: there is no verb to run.
#[test]
fn a_product_that_is_gone_is_left() {
    let mut host = Host::rolled_back();
    host.exe = false;
    let (settle, said) = run(&mut host);
    assert!(settle.is_none() && host.did.is_empty());
    assert!(said.contains("roomlerd.exe is not there"), "{said}");
}
