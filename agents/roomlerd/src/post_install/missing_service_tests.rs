// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — one test for each acceptance row of the issue, on a scripted host
//! with a virtual clock.

use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const EXE: &str = r"C:\Program Files\Roomler\roomlerd.exe";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_string(), value.to_string())
}

/// What an operator's SystemContext device had: the switch, and a kill switch.
fn environment() -> Vec<(String, String)> {
    vec![
        pair(SYSTEM_CONTEXT_SWITCH, "1"),
        pair("ROOMLERD_SFTP_AS_USER", "0"),
    ]
}

fn registered_before() -> ServiceBefore {
    ServiceBefore::new(Before::Registered, Some(environment()))
}

/// A machine: its SCM entry, its installer, and the installed binary.
struct Host {
    clock: Rc<Cell<Duration>>,
    entry: ServiceLook,
    /// What happens to the entry by itself, at an instant.
    later: Vec<(Duration, ServiceLook)>,
    /// Windows Installer runs until then.
    installer_until: Duration,
    may_create: Result<(), u32>,
    exe: bool,
    /// The installed files go at that instant (an uninstall).
    exe_gone_at: Option<Duration>,
    /// What each registration answers, and whether the service is there after
    /// it; once empty, it registers.
    registers: Vec<(Result<(), String>, bool)>,
    /// How long one takes.
    register_takes: Duration,
    environment: Vec<(String, String)>,
    enable: Result<(), String>,
    /// Every act on the machine, in order, with its instant in seconds.
    did: Rc<RefCell<Vec<(u64, String)>>>,
}

impl Host {
    /// An install that ended and left no service.
    fn without_service() -> Self {
        Self {
            clock: Rc::new(Cell::new(Duration::ZERO)),
            entry: ServiceLook::Missing,
            later: Vec::new(),
            installer_until: Duration::ZERO,
            may_create: Ok(()),
            exe: true,
            exe_gone_at: None,
            registers: Vec::new(),
            register_takes: secs(1),
            environment: Vec::new(),
            enable: Ok(()),
            did: Rc::default(),
        }
    }

    fn did(&mut self, what: impl Into<String>) {
        let at = self.clock.get().as_secs();
        self.did.borrow_mut().push((at, what.into()));
    }

    fn acts(&self) -> Vec<String> {
        self.did.borrow().iter().map(|(_, a)| a.clone()).collect()
    }

    fn take(&mut self, d: Duration) {
        self.clock.set(self.clock.get() + d);
    }
}

impl ServiceHandle for Host {
    fn look(&mut self) -> ServiceLook {
        let now = self.clock.get();
        while let Some(i) = self.later.iter().position(|(at, _)| *at <= now) {
            self.entry = self.later.remove(i).1;
        }
        self.entry
    }

    fn start(&mut self) -> Result<(), u32> {
        self.did("start");
        match self.look() {
            ServiceLook::Stopped => {
                self.entry = ServiceLook::Running;
                Ok(())
            }
            ServiceLook::Missing => Err(1060),
            ServiceLook::Marked => Err(1072),
            _ => Err(1056),
        }
    }
}

impl RegisterHandle for Host {
    fn installer_running(&mut self) -> bool {
        self.clock.get() < self.installer_until
    }

    fn may_create(&mut self) -> Result<(), u32> {
        self.may_create
    }

    fn installed_exe(&mut self) -> Option<PathBuf> {
        let gone = self.exe_gone_at.is_some_and(|at| self.clock.get() >= at);
        (self.exe && !gone).then(|| PathBuf::from(EXE))
    }

    fn register(&mut self, exe: &Path) -> Result<(), String> {
        self.did(format!("register {}", exe.display()));
        self.take(self.register_takes);
        let (answer, there) = if self.registers.is_empty() {
            (Ok(()), true)
        } else {
            self.registers.remove(0)
        };
        if there {
            self.entry = ServiceLook::Stopped;
            self.later.clear();
        }
        answer
    }

    fn restore_environment(&mut self, entries: &[(String, String)]) -> Result<(), String> {
        self.did("restore");
        self.environment = entries.to_vec();
        Ok(())
    }

    fn enable_system_context(&mut self, exe: &Path) -> Result<(), String> {
        self.did(format!("enable {}", exe.display()));
        if self.enable.is_ok() {
            self.entry = ServiceLook::Running;
        }
        self.enable.clone()
    }
}

/// The outcome, and every story `keep` was given.
struct Ended {
    settle: ServiceSettle,
    missing: Option<MissingService>,
    kept: Vec<MissingService>,
}

impl Ended {
    fn steps(&self) -> String {
        self.missing
            .as_ref()
            .map(|m| m.steps.join("; "))
            .unwrap_or_default()
    }
}

fn run_with(host: &mut Host, before: Option<&ServiceBefore>, wanted: bool) -> Ended {
    let clock = host.clock.clone();
    let tick = host.clock.clone();
    let mut kept = Vec::new();
    let (settle, missing) = settle_or_register(
        "Roomler",
        host,
        before,
        wanted,
        || clock.get(),
        |d| tick.set(tick.get() + d),
        |m| kept.push(m.clone()),
    );
    Ended {
        settle,
        missing,
        kept,
    }
}

fn run(host: &mut Host, before: &ServiceBefore) -> Ended {
    run_with(host, Some(before), true)
}

/// Row 1, and row 2: the service is registered again with the installed
/// binary, its whole Environment comes back before anything starts it, and
/// SystemContext goes on through the MSI's own verb. The watcher asks nothing
/// about the install's verdict, so a success and a rollback are one path.
#[test]
fn a_missing_service_is_registered_again_in_the_mode_it_had() {
    let mut host = Host::without_service();
    let ended = run(&mut host, &registered_before());

    assert_eq!(
        host.acts(),
        [
            format!("register {EXE}"),
            "restore".to_string(),
            format!("enable {EXE}"),
        ]
    );
    assert_eq!(host.environment, environment());
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    let missing = ended.missing.clone().unwrap();
    assert!(missing.registered, "{missing:?}");
    assert!(
        ended
            .steps()
            .contains("service install --as-service: done; its Environment put back (ROOMLERD_ENABLE_SYSTEM_SWAP, ROOMLERD_SFTP_AS_USER): done; enable-system-context: done"),
        "{}",
        ended.steps()
    );
    // What a watcher ended in the middle leaves behind: each step as it ends.
    assert_eq!(ended.kept.len(), missing.steps.len());
    assert_eq!(ended.kept.last(), Some(&missing));
}

/// Row 2 the other way: a device without SystemContext gets its entries back
/// and is started by the settle, never switched.
#[test]
fn a_device_without_system_context_is_not_switched_on() {
    for (environment, acts) in [
        (Vec::new(), vec!["start"]),
        (
            vec![pair("ROOMLERD_SFTP_AS_USER", "0")],
            vec!["restore", "start"],
        ),
        // Any value but the installer's own "1" is the entry's business: it
        // comes back as it was, and the installer's verb is not run.
        (
            vec![pair(SYSTEM_CONTEXT_SWITCH, "0")],
            vec!["restore", "start"],
        ),
    ] {
        let mut host = Host::without_service();
        let before = ServiceBefore::new(Before::Registered, Some(environment.clone()));
        let ended = run(&mut host, &before);
        assert_eq!(host.acts()[1..], acts, "{environment:?}");
        assert_eq!(host.environment, environment);
        assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
        assert!(!ended.steps().contains("enable-system-context"));
    }
}

/// Nobody could read the Environment: the service comes back, and the record
/// says that the mode and the entries are not known.
#[test]
fn an_environment_nobody_read_is_said_and_none_is_put_back() {
    let mut host = Host::without_service();
    let ended = run(&mut host, &ServiceBefore::new(Before::Registered, None));
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert!(host.environment.is_empty());
    assert!(!host.acts().iter().any(|a| a.starts_with("enable")));
    assert!(ended.steps().contains("Environment"), "{}", ended.steps());
    assert!(
        ended.steps().contains("SystemContext mode"),
        "{}",
        ended.steps()
    );
}

/// The verb failed: the switch was put back with the rest, so the settle still
/// starts the service in its mode, and the record says what the verb answered.
#[test]
fn a_failed_enable_still_leaves_the_switch_and_a_running_service() {
    let mut host = Host::without_service();
    host.enable = Err("exit 1: waiting for RUNNING".to_string());
    let ended = run(&mut host, &registered_before());
    assert!(host.environment.contains(&pair(SYSTEM_CONTEXT_SWITCH, "1")));
    assert_eq!(host.acts().last().map(String::as_str), Some("start"));
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert!(
        ended
            .steps()
            .contains("enable-system-context: exit 1: waiting for RUNNING"),
        "{}",
        ended.steps()
    );
}

/// Row 3: an entry that is marked for deletion is not a service. It is never
/// started, and the registration, which waits a 1072 out, is what answers it.
#[test]
fn a_marked_entry_is_registered_again_and_never_started() {
    let mut host = Host::without_service();
    host.entry = ServiceLook::Marked;
    host.register_takes = secs(40);
    let ended = run(&mut host, &registered_before());
    assert_eq!(host.acts()[0], format!("register {EXE}"));
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert!(ended.missing.unwrap().registered);
}

/// Row 3, the bound: an entry held for good is asked for [`MAX_REGISTERS`]
/// times, each within its own bound, and then the record says so.
#[test]
fn an_entry_held_for_good_ends_the_tries() {
    let mut host = Host::without_service();
    host.entry = ServiceLook::Marked;
    let refused = "exit 1: still marked for deletion";
    host.registers = vec![(Err(refused.to_string()), false); 10];
    let ended = run(&mut host, &registered_before());

    assert_eq!(host.acts().len(), MAX_REGISTERS as usize);
    assert_eq!(ended.settle.verdict, ServiceVerdict::NotInstalled);
    let missing = ended.missing.unwrap();
    assert!(!missing.registered);
    assert_eq!(
        missing.steps,
        vec![format!("service install --as-service: {refused}"); MAX_REGISTERS as usize]
    );
    let tried_for = (secs(1) + REGISTER_PAUSE) * MAX_REGISTERS;
    assert!(host.clock.get() <= tried_for, "{:?}", host.clock.get());
}

/// The service decides, not the child's exit: one ended at its budget may have
/// registered it, and one that answered well may not.
#[test]
fn the_service_itself_says_whether_it_is_registered() {
    let mut host = Host::without_service();
    host.registers = vec![
        (Ok(()), false),
        (Err("no answer in 60 s".to_string()), true),
    ];
    let ended = run(&mut host, &registered_before());
    assert_eq!(
        host.acts()
            .iter()
            .filter(|a| a.starts_with("register"))
            .count(),
        2
    );
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert_eq!(host.environment, environment());
}

/// Row 4: a watcher whose account may not create a service says so, and starts
/// nothing that could only fail.
#[test]
fn an_account_that_may_not_create_a_service_says_so() {
    let mut host = Host::without_service();
    host.may_create = Err(5);
    let ended = run(&mut host, &registered_before());
    assert!(host.acts().is_empty(), "{:?}", host.acts());
    assert_eq!(ended.settle.verdict, ServiceVerdict::NotInstalled);
    let steps = ended.steps();
    assert!(
        steps.contains("may not create a service (error 5)"),
        "{steps}"
    );
    assert!(!ended.missing.unwrap().registered);
}

/// A person is never undone: each reason leaves the machine as it is and is in
/// the record.
#[test]
fn a_service_a_person_did_without_stays_away() {
    let was = |state| ServiceBefore::new(state, Some(environment()));
    for (before, wanted, why) in [
        (Some(was(Before::Absent)), true, "not registered before"),
        (Some(was(Before::Disabled)), true, "disabled before"),
        (Some(was(Before::Unreadable)), true, "could not be read"),
        (None, true, "nobody read"),
        (
            Some(was(Before::Registered)),
            false,
            "ROOMLERD_WATCHER_RELAUNCH=0",
        ),
    ] {
        let mut host = Host::without_service();
        let ended = run_with(&mut host, before.as_ref(), wanted);
        assert!(host.acts().is_empty(), "{why}: {:?}", host.acts());
        let steps = ended.steps();
        assert!(steps.starts_with("left as it is: "), "{steps}");
        assert!(steps.contains(why), "{why}: {steps}");
        assert!(!ended.missing.unwrap().registered);
    }
}

/// `service uninstall` by a person while the watcher looks on: it was there
/// after the install, so the install did register it.
#[test]
fn a_service_removed_while_the_watcher_looks_on_stays_removed() {
    let mut host = Host::without_service();
    host.entry = ServiceLook::Running;
    host.later = vec![
        (secs(4), ServiceLook::StopPending),
        (secs(6), ServiceLook::Missing),
    ];
    let ended = run(&mut host, &registered_before());
    assert!(host.acts().is_empty(), "{:?}", host.acts());
    assert!(
        ended.steps().contains("removed while the watcher"),
        "{}",
        ended.steps()
    );
}

/// The MSI is still at work: between the old product's removal and
/// `RegisterService` a missing service is normal, and the MSI's own
/// registration is waited for, not raced.
#[test]
fn the_msis_own_registration_is_waited_for() {
    let mut host = Host::without_service();
    host.installer_until = secs(30);
    host.later = vec![(secs(20), ServiceLook::Stopped)];
    let ended = run(&mut host, &registered_before());
    assert_eq!(host.acts(), ["start"]);
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    let missing = ended.missing.clone().unwrap();
    assert!(missing.registered);
    assert_eq!(missing.steps, ["registered by somebody else 20 s later"]);
}

/// An uninstall at work: it has removed the service and not yet the files. The
/// watcher waits for it, and then there is nothing to register.
#[test]
fn an_uninstall_at_work_is_waited_out_and_leaves_nothing_to_register() {
    let mut host = Host::without_service();
    host.installer_until = secs(9);
    host.exe_gone_at = Some(secs(8));
    let ended = run(&mut host, &registered_before());
    assert!(host.acts().is_empty(), "{:?}", host.acts());
    let steps = ended.steps();
    assert!(
        steps.contains("waited 9 s for Windows Installer"),
        "{steps}"
    );
    assert!(steps.contains("roomlerd.exe is not there"), "{steps}");
}

/// Another product's installs never keep the device offline past the bound.
#[test]
fn an_installer_that_never_ends_is_waited_for_within_its_bound() {
    let mut host = Host::without_service();
    host.installer_until = secs(100_000);
    let ended = run(&mut host, &registered_before());
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    let first = host.did.borrow()[0].clone();
    assert_eq!(
        first,
        (INSTALLER_QUIET_BUDGET.as_secs(), format!("register {EXE}"))
    );
    assert!(ended.steps().contains("still ran 180 s later"));
}

/// A healthy install is settled exactly as before, and its record says nothing
/// of a missing service.
#[test]
fn a_service_that_is_there_is_only_settled() {
    let mut host = Host::without_service();
    host.entry = ServiceLook::Stopped;
    let ended = run(&mut host, &registered_before());
    assert_eq!(host.acts(), ["start"]);
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert_eq!(ended.missing, None);
    assert!(ended.kept.is_empty());
}

/// What the updater hands on comes back whole, whatever an entry holds.
#[test]
fn what_the_updater_read_comes_back_as_it_was() {
    let before = ServiceBefore::new(
        Before::Registered,
        Some(vec![
            pair(SYSTEM_CONTEXT_SWITCH, "1"),
            pair("ROOMLERD_ODD", "100%|a[b]{c}\"\t\u{2603}=x"),
            pair("", "C:=C:\\"),
        ]),
    );
    assert_eq!(before.system_context, Some(true));
    assert_eq!(
        ServiceBefore::decode(&before.encode().unwrap()),
        Some(before)
    );
    for junk in ["", "1", "{}", "{\"state\":\"gone\"}"] {
        assert_eq!(ServiceBefore::decode(junk), None, "{junk:?}");
    }
}

/// A block too large for one variable stays behind, and what is known without
/// it still goes.
#[test]
fn an_environment_too_large_to_hand_on_leaves_the_rest() {
    let before = ServiceBefore::new(
        Before::Registered,
        Some(vec![
            pair(SYSTEM_CONTEXT_SWITCH, "1"),
            pair("ROOMLERD_BIG", &"x".repeat(BEFORE_MAX)),
        ]),
    );
    let value = before.encode().unwrap();
    assert!(value.len() < BEFORE_MAX);
    let back = ServiceBefore::decode(&value).unwrap();
    assert_eq!(back.environment, None);
    assert_eq!(back.system_context, Some(true));
    // Then the switch alone is put back, by the verb.
    let mut host = Host::without_service();
    run(&mut host, &back);
    assert_eq!(host.acts()[1], format!("enable {EXE}"));
}

/// The values travel in the watcher's environment and nowhere else, and a value
/// this process inherited never reaches the next watcher.
#[test]
fn the_hand_over_is_one_variable_and_never_an_inherited_one() {
    let mut cmd = std::process::Command::new("roomlerd-watch.exe");
    let value = registered_before().encode().unwrap();
    hand_over(&mut cmd, Some(&value));
    assert_eq!(cmd.get_args().count(), 0);
    let set: Vec<_> = cmd.get_envs().collect();
    assert_eq!(set, [(BEFORE_ENV.as_ref(), Some(value.as_ref()))]);

    hand_over(&mut cmd, None);
    let set: Vec<_> = cmd.get_envs().collect();
    assert_eq!(set, [(BEFORE_ENV.as_ref(), None)], "removed, not inherited");
}

/// No value reaches a log or the record: `{:?}` and every step name entries.
#[test]
fn a_value_reaches_neither_a_log_line_nor_the_record() {
    let before = ServiceBefore::new(
        Before::Registered,
        Some(vec![pair("ROOMLERD_TOKENISH", "s3cret-value")]),
    );
    assert!(!format!("{before:?}").contains("s3cret"), "{before:?}");
    assert!(format!("{before:?}").contains("ROOMLERD_TOKENISH"));
    let mut host = Host::without_service();
    let ended = run(&mut host, &before);
    assert!(ended.steps().contains("ROOMLERD_TOKENISH"));
    assert!(!ended.steps().contains("s3cret"), "{}", ended.steps());
}

/// The record: the note says that the service was missing and whether it is
/// registered again; the typed field round-trips, and is left out when the
/// service was there.
#[test]
fn the_record_says_the_service_was_missing_and_what_came_of_it() {
    let mut host = Host::without_service();
    let ended = run(&mut host, &registered_before());
    let note = super::super::service_note("Roomler", &ended.settle, ended.missing.as_ref());
    assert!(note.starts_with("service Roomler: running ("), "{note}");
    assert!(
        note.contains("it was missing after the install and is registered again ("),
        "{note}"
    );

    let mut host = Host::without_service();
    host.may_create = Err(5);
    let ended = run(&mut host, &registered_before());
    let note = super::super::service_note("Roomler", &ended.settle, ended.missing.as_ref());
    assert!(
        note.starts_with("service Roomler: NOT REGISTERED ("),
        "{note}"
    );
    assert!(note.contains("was not registered again ("), "{note}");

    let json = serde_json::to_string(ended.missing.as_ref().unwrap()).unwrap();
    let back: MissingService = serde_json::from_str(&json).unwrap();
    assert_eq!(Some(back), ended.missing);
}
