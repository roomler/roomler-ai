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

/// One try at registering: what the child answers and says, and what is there
/// after it (`None`: whatever is there by itself).
#[derive(Clone)]
struct Try {
    answer: Result<(), String>,
    created: Option<bool>,
    leaves: Option<ServiceLook>,
}

impl Try {
    /// It registers the service and says so.
    fn registers() -> Self {
        Self {
            answer: Ok(()),
            created: Some(true),
            leaves: Some(ServiceLook::Stopped),
        }
    }

    /// It answers an error, says nothing else and registers nothing.
    fn refused(why: &str) -> Self {
        Self {
            answer: Err(why.to_string()),
            created: None,
            leaves: None,
        }
    }
}

/// A machine: its SCM entry, its installer, and the installed binary.
struct Host {
    clock: Rc<Cell<Duration>>,
    entry: ServiceLook,
    /// What happens to the entry by itself, at an instant.
    later: Vec<(Duration, ServiceLook)>,
    /// Windows Installer runs until then.
    installer_until: Duration,
    /// And again, from one instant to the next.
    installer_again: Option<(Duration, Duration)>,
    /// What asking takes, as every call does on a real clock.
    asking_takes: Duration,
    may_create: Result<(), u32>,
    exe: bool,
    /// The installed files go at that instant (an uninstall).
    exe_gone_at: Option<Duration>,
    /// What each try comes to; once empty, it registers.
    registers: Vec<Try>,
    /// How long one takes.
    register_takes: Duration,
    /// Another program has the installed binary open, from one instant to the
    /// next.
    in_use: Vec<(Duration, Duration)>,
    /// When a verb was asked for and not started, in seconds.
    asked_at: Vec<u64>,
    environment: Vec<(String, String)>,
    restore: Result<(), String>,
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
            installer_again: None,
            asking_takes: Duration::from_millis(3),
            may_create: Ok(()),
            exe: true,
            exe_gone_at: None,
            registers: Vec::new(),
            register_takes: secs(1),
            in_use: Vec::new(),
            asked_at: Vec::new(),
            environment: Vec::new(),
            restore: Ok(()),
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

    /// The instants of the tries, in seconds.
    fn tried_at(&self) -> Vec<u64> {
        let did = self.did.borrow();
        let tries = did.iter().filter(|(_, a)| a.starts_with("register"));
        tries.map(|(at, _)| *at).collect()
    }

    fn take(&mut self, d: Duration) {
        self.clock.set(self.clock.get() + d);
    }

    /// A start of the installed binary: what it answers while another program
    /// has that open, asked for as long as the real one asks.
    fn starts(&mut self) -> Result<(), NotDone> {
        let now = self.clock.get();
        let at_work = self
            .in_use
            .iter()
            .find(|(from, to)| (*from..*to).contains(&now));
        let Some((_, until)) = at_work.copied() else {
            return Ok(());
        };
        self.take((until - now).min(ASKS));
        if until - now <= ASKS {
            return Ok(());
        }
        self.asked_at.push(now.as_secs());
        Err(NotDone {
            in_use: true,
            why: IN_USE.to_string(),
        })
    }
}

/// How long one start asks for a binary in use, and what it says then.
const ASKS: Duration = Duration::from_secs(5);
const IN_USE: &str = "roomlerd.exe was not started: another program has it open";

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
        self.take(self.asking_takes);
        let now = self.clock.get();
        now < self.installer_until
            || self
                .installer_again
                .is_some_and(|(from, to)| (from..to).contains(&now))
    }

    fn may_create(&mut self) -> Result<(), u32> {
        self.may_create
    }

    fn installed_exe(&mut self) -> Option<PathBuf> {
        let gone = self.exe_gone_at.is_some_and(|at| self.clock.get() >= at);
        (self.exe && !gone).then(|| PathBuf::from(EXE))
    }

    fn register(&mut self, exe: &Path) -> Tried {
        if let Err(not) = self.starts() {
            return Tried {
                answer: Err(not),
                created: None,
            };
        }
        self.did(format!("register {}", exe.display()));
        self.take(self.register_takes);
        let what = if self.registers.is_empty() {
            Try::registers()
        } else {
            self.registers.remove(0)
        };
        if let Some(look) = what.leaves {
            self.entry = look;
            self.later.clear();
        }
        Tried {
            answer: what.answer.map_err(NotDone::from),
            created: what.created,
        }
    }

    fn restore_environment(&mut self, entries: &[(String, String)]) -> Result<(), String> {
        self.did("restore");
        if self.restore.is_ok() {
            self.environment = entries.to_vec();
        }
        self.restore.clone()
    }

    fn enable_system_context(&mut self, exe: &Path) -> Result<(), NotDone> {
        self.starts()?;
        self.did(format!("enable {}", exe.display()));
        self.take(secs(1));
        if self.enable.is_ok() {
            self.entry = ServiceLook::Running;
        }
        self.enable.clone().map_err(NotDone::from)
    }
}

/// The outcome, and every story `keep` was given.
struct Ended {
    settle: ServiceSettle,
    missing: Option<MissingService>,
    kept: Vec<MissingService>,
    /// When each was, in seconds.
    kept_at: Vec<u64>,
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
    let (mut kept, mut kept_at) = (Vec::new(), Vec::new());
    let (settle, missing) = settle_or_register(
        "Roomler",
        host,
        before,
        wanted,
        || clock.get(),
        |d| tick.set(tick.get() + d),
        |m| {
            kept.push(m.clone());
            kept_at.push(clock.get().as_secs());
        },
    );
    Ended {
        settle,
        missing,
        kept,
        kept_at,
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

/// The entries could not be put back: SystemContext is switched on all the
/// same, by the verb, and the record has both answers.
#[test]
fn a_failed_restore_still_switches_the_mode_on() {
    let mut host = Host::without_service();
    host.restore = Err("Access is denied. (os error 5)".to_string());
    let ended = run(&mut host, &registered_before());
    assert_eq!(
        host.acts(),
        [
            format!("register {EXE}"),
            "restore".to_string(),
            format!("enable {EXE}"),
        ]
    );
    assert!(
        ended.steps().ends_with(
            "ROOMLERD_SFTP_AS_USER): Access is denied. (os error 5); enable-system-context: done"
        ),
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
    host.registers = vec![Try::refused(refused); 10];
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

/// Between two tries whatever refused the first one gets its moment.
#[test]
fn a_moment_passes_between_two_tries() {
    let mut host = Host::without_service();
    host.registers = vec![Try::refused("exit 1: access is denied"); 2];
    let ended = run(&mut host, &registered_before());
    let every = 1 + REGISTER_PAUSE.as_secs();
    assert_eq!(host.tried_at(), [0, every, 2 * every]);
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
}

/// The service decides, not the child's exit: one ended at its budget may have
/// registered it, and one that answered well may not.
#[test]
fn the_service_itself_says_whether_it_is_registered() {
    let mut host = Host::without_service();
    host.registers = vec![
        Try {
            leaves: None,
            ..Try::registers()
        },
        Try {
            answer: Err("no answer in 120 s".to_string()),
            ..Try::registers()
        },
    ];
    let ended = run(&mut host, &registered_before());
    assert_eq!(host.tried_at().len(), 2);
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert_eq!(host.environment, environment());
}

/// The SCM stops answering after a try: the child's answer is all there is, and
/// it counts.
#[test]
fn a_try_nobody_can_check_counts_by_its_answer() {
    for (answer, created) in [
        (Ok(()), Some(true)),
        (Ok(()), None),
        (Err("no answer in 120 s".to_string()), Some(true)),
    ] {
        let mut host = Host::without_service();
        host.registers = vec![Try {
            answer,
            created,
            leaves: Some(ServiceLook::Unreadable),
        }];
        let ended = run(&mut host, &registered_before());
        assert_eq!(host.tried_at().len(), 1, "{:?}", host.acts());
        assert_eq!(host.environment, environment());
        assert!(ended.missing.unwrap().registered);
    }
}

/// Whose is the service that is there after a try? The child's own word says,
/// however it ended: it created it, so it gets back what the removed one had.
#[test]
fn a_try_that_registered_the_service_counts_however_it_ended() {
    for (answer, created) in [
        (Err("no answer in 120 s".to_string()), Some(true)),
        (Err("exit 1: the log is full".to_string()), Some(true)),
        // A release that says it in other words: its exit code is left.
        (Ok(()), None),
    ] {
        let mut host = Host::without_service();
        host.registers = vec![Try {
            answer: answer.clone(),
            created,
            leaves: Some(ServiceLook::Stopped),
        }];
        let ended = run(&mut host, &registered_before());
        assert_eq!(
            host.acts(),
            [
                format!("register {EXE}"),
                "restore".to_string(),
                format!("enable {EXE}"),
            ],
            "{answer:?}"
        );
        assert_eq!(host.environment, environment());
        assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
        assert!(!ended.steps().contains("left as they are"));
    }
}

/// The other way: somebody else registered the service during the try. The child
/// says that it found one, or ended in an error and said nothing: it is settled,
/// and its `Environment` and its mode stay as they are.
#[test]
fn a_service_somebody_else_registers_during_a_try_is_only_settled() {
    let refused = || Err("exit 1: still marked for deletion".to_string());
    for (answer, created, why) in [
        (Ok(()), Some(false), "that try found it registered"),
        (refused(), Some(false), "that try found it registered"),
        (refused(), None, "did not say that it registered it"),
        (
            Err("no answer in 120 s".to_string()),
            None,
            "did not say that it registered it",
        ),
    ] {
        let mut host = Host::without_service();
        host.registers = vec![Try {
            answer: answer.clone(),
            created,
            leaves: None,
        }];
        host.register_takes = secs(45);
        host.later = vec![(secs(30), ServiceLook::Stopped)];
        let ended = run(&mut host, &registered_before());
        assert_eq!(
            host.acts(),
            [format!("register {EXE}"), "start".to_string()],
            "{answer:?} {created:?}"
        );
        assert!(host.environment.is_empty());
        assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
        let steps = ended.steps();
        assert!(steps.contains(why), "{steps}");
        assert!(steps.contains("left as they are"), "{steps}");
        assert!(ended.missing.unwrap().registered);
    }
}

/// Before every try, not only the first: the service is looked for again.
#[test]
fn a_service_somebody_else_registers_between_two_tries_is_only_settled() {
    let mut host = Host::without_service();
    host.registers = vec![Try::refused("exit 1: still marked for deletion"); 3];
    host.later = vec![(secs(6), ServiceLook::Stopped)];
    let ended = run(&mut host, &registered_before());
    assert_eq!(
        host.acts(),
        [format!("register {EXE}"), "start".to_string()]
    );
    assert!(host.environment.is_empty());
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert!(
        ended
            .steps()
            .ends_with("registered by somebody else 11 s later: its Environment and its SystemContext mode are left as they are"),
        "{}",
        ended.steps()
    );
}

/// And an installer somebody started after the first try is waited for: the
/// service it registers is its own.
#[test]
fn an_installer_at_work_before_a_later_try_is_waited_for() {
    let mut host = Host::without_service();
    host.registers = vec![Try::refused("exit 1: still marked for deletion"); 3];
    host.installer_again = Some((secs(5), secs(40)));
    host.later = vec![(secs(30), ServiceLook::Stopped)];
    let ended = run(&mut host, &registered_before());
    assert_eq!(
        host.acts(),
        [format!("register {EXE}"), "start".to_string()]
    );
    assert!(host.environment.is_empty());
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);

    // One that registers nothing is waited out, and the tries go on.
    let mut host = Host::without_service();
    host.registers = vec![Try::refused("exit 1: still marked for deletion")];
    host.installer_again = Some((secs(5), secs(40)));
    let ended = run(&mut host, &registered_before());
    assert_eq!(host.tried_at(), [0, 40]);
    assert_eq!(host.environment, environment());
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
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

/// The off switch where a per-Machine device keeps it, the service's own
/// `Environment`: an attended worker's watcher does not inherit that block, and
/// finds the switch only in what the updater read. A block too large to hand on
/// does not lose it.
#[test]
fn the_off_switch_in_the_services_own_environment_counts() {
    let with = |value: &str, more: &str| {
        ServiceBefore::new(
            Before::Registered,
            Some(vec![
                pair(SYSTEM_CONTEXT_SWITCH, "1"),
                pair("roomlerd_Watcher_Relaunch", value),
                pair("ROOMLERD_BIG", more),
            ]),
        )
    };
    let large = with("0", &"x".repeat(BEFORE_MAX));
    let handed_on = ServiceBefore::decode(&large.encode().unwrap()).unwrap();
    assert_eq!(handed_on.environment, None);
    for before in [with("0", ""), with(" 0 ", ""), handed_on] {
        let mut host = Host::without_service();
        let ended = run(&mut host, &before);
        assert!(host.acts().is_empty(), "{:?}", host.acts());
        let steps = ended.steps();
        assert!(steps.contains("ROOMLERD_WATCHER_RELAUNCH=0"), "{steps}");
        assert!(!ended.missing.unwrap().registered);
    }
    // Any other value is no switch, here as in the watcher's own environment.
    let mut host = Host::without_service();
    assert!(run(&mut host, &with("1", "")).missing.unwrap().registered);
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
    assert_eq!(
        missing.steps,
        [
            "registered by somebody else 20 s later: its Environment and its SystemContext mode are left as they are"
        ]
    );
    // The record a watcher ended in the settle leaves says it too.
    assert_eq!(ended.kept.last(), Some(&missing));
}

/// A binary in use has been asked for nothing yet: it is asked again, and all of
/// the [`MAX_REGISTERS`] tries are still there when it is free. The record has
/// the first of these answers, and is written again right before each ask, for
/// the worker that comes of it goes by when that was.
#[test]
fn a_binary_in_use_uses_up_none_of_the_tries() {
    let mut host = Host::without_service();
    host.in_use = vec![(secs(0), secs(200))];
    host.registers = vec![Try::refused("exit 1: access is denied"); 2];
    let ended = run(&mut host, &registered_before());

    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert!(ended.missing.as_ref().unwrap().registered);
    assert_eq!(host.tried_at().len(), MAX_REGISTERS as usize);
    assert!(host.tried_at()[0] >= 200, "{:?}", host.tried_at());
    assert!(host.asked_at.len() > 10, "{:?}", host.asked_at);
    for asked in &host.asked_at[1..] {
        assert!(
            ended.kept_at.contains(asked),
            "{asked}: {:?}",
            ended.kept_at
        );
    }
    let steps = ended.steps();
    assert_eq!(steps.matches(IN_USE).count(), 1, "{steps}");
    assert!(steps.starts_with("service install --as-service"), "{steps}");
}

/// One that stays in use is asked for within the budget, and the record says how
/// long that was.
#[test]
fn a_binary_that_stays_in_use_is_asked_for_within_its_budget() {
    let mut host = Host::without_service();
    host.in_use = vec![(secs(0), secs(100_000))];
    let ended = run(&mut host, &registered_before());
    assert!(host.acts().is_empty(), "{:?}", host.acts());
    assert_eq!(ended.settle.verdict, ServiceVerdict::NotInstalled);
    assert!(!ended.missing.as_ref().unwrap().registered);
    let asked = host.clock.get();
    let most = IN_USE_BUDGET + REGISTER_PAUSE + ASKS * 2;
    assert!(asked >= IN_USE_BUDGET && asked <= most, "{asked:?}");
    let steps = ended.steps();
    assert!(steps.contains("not asked for any longer"), "{steps}");
    assert_eq!(ended.missing.unwrap().steps.len(), 2, "{steps}");
}

/// The service is looked at before each ask: one that somebody else registered
/// meanwhile is theirs, and a product that is gone is left.
#[test]
fn what_happens_while_the_binary_is_in_use_counts() {
    let mut host = Host::without_service();
    host.in_use = vec![(secs(0), secs(100_000))];
    host.later = vec![(secs(60), ServiceLook::Stopped)];
    let ended = run(&mut host, &registered_before());
    assert_eq!(host.acts(), ["start"]);
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    assert!(ended.steps().contains("somebody else"), "{}", ended.steps());

    let mut host = Host::without_service();
    host.in_use = vec![(secs(0), secs(100_000))];
    host.exe_gone_at = Some(secs(60));
    let ended = run(&mut host, &registered_before());
    assert!(host.acts().is_empty() && host.clock.get() < secs(80));
    assert!(ended.steps().contains("is not there"), "{}", ended.steps());
}

/// SystemContext goes on once the binary is free, and the record was written right
/// before the verb, however long that took.
#[test]
fn system_context_is_turned_on_once_the_binary_is_free() {
    let mut host = Host::without_service();
    host.in_use = vec![(secs(1), secs(250))];
    let ended = run(&mut host, &registered_before());
    let enable = format!("enable {EXE}");
    assert_eq!(
        host.acts(),
        [format!("register {EXE}"), "restore".into(), enable]
    );
    let steps = ended.steps();
    assert_eq!(steps.matches(IN_USE).count(), 1, "{steps}");
    assert!(steps.ends_with("enable-system-context: done"), "{steps}");

    let up = host.did.borrow().last().unwrap().0;
    let written = ended.kept_at.iter().rfind(|at| **at <= up).unwrap();
    assert!(up - written <= ASKS.as_secs(), "{written}, then {up}");
}

/// All the steps share one budget. What is left of the service's settings then
/// is in the record, and the service is started.
#[test]
fn the_steps_share_one_budget_for_a_binary_in_use() {
    let mut host = Host::without_service();
    host.in_use = vec![(secs(0), secs(200)), (secs(201), secs(100_000))];
    let ended = run(&mut host, &registered_before());
    assert_eq!(
        host.acts(),
        [format!("register {EXE}"), "restore".into(), "start".into()]
    );
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    let last = *host.asked_at.last().unwrap();
    assert!((280..=330).contains(&last), "{:?}", host.asked_at);
    let steps = ended.steps();
    assert!(steps.contains("not asked for any longer"), "{steps}");
}

/// A record that another program has open is not one that is missing.
#[cfg(target_os = "windows")]
#[test]
fn a_record_in_use_is_not_a_missing_one() {
    use super::super::rolled_back_mode::Recorded;
    use roomler_node_core::no_wait::Held;
    let in_use = on_windows::recorded(Err(Held.into()));
    assert_eq!(in_use, Recorded::InUse);
    let no_access = std::io::Error::from_raw_os_error(5);
    assert_eq!(on_windows::recorded(Err(no_access)), Recorded::Is(None));
    assert_eq!(on_windows::recorded(Ok(None)), Recorded::Is(None));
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

/// No installer runs: asking takes its milliseconds on a real clock, and that is
/// no wait to put in the record.
#[test]
fn a_wait_under_a_second_is_not_in_the_record() {
    let mut host = Host::without_service();
    let ended = run(&mut host, &registered_before());
    assert!(host.clock.get() > Duration::ZERO);
    assert!(!ended.steps().contains("waited"), "{}", ended.steps());
}

/// Another product's installs never keep the device offline past the bound,
/// which all the tries share: the later ones do not wait it out again.
#[test]
fn an_installer_that_never_ends_is_waited_for_within_its_bound() {
    let mut host = Host::without_service();
    host.installer_until = secs(100_000);
    host.registers = vec![Try::refused("exit 1: access is denied"); 2];
    let ended = run(&mut host, &registered_before());
    assert_eq!(ended.settle.verdict, ServiceVerdict::Running);
    let bound = INSTALLER_QUIET_BUDGET.as_secs();
    let every = 1 + REGISTER_PAUSE.as_secs();
    assert_eq!(host.tried_at(), [bound, bound + every, bound + 2 * every]);
    let said = ended.steps().matches("still ran 180 s later").count();
    assert_eq!(said, 1, "{}", ended.steps());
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

/// #5379 — the switch that brings the way before back counts in the service's own
/// `Environment`, and is handed on like the other one. A value of an older updater,
/// which has no word for it, reads as not switched.
#[test]
fn the_switch_of_a_stuck_install_is_handed_over() {
    use super::super::stuck_install::ONLY_OURS_ENV;
    for (value, switched) in [("0", true), (" 0 ", true), ("1", false)] {
        let entries = vec![pair(&ONLY_OURS_ENV.to_lowercase(), value)];
        let before = ServiceBefore::new(Before::Registered, Some(entries));
        assert_eq!(before.every_installer, switched, "{value:?}");
        assert!(!before.turned_off, "the other switch is another");
        let back = ServiceBefore::decode(&before.encode().unwrap()).unwrap();
        assert_eq!(back, before);
    }
    let older = r#"{"state":"registered","environment":[["ROOMLERD_WATCHER_RELAUNCH","0"]],"turned_off":true}"#;
    let older = ServiceBefore::decode(older).unwrap();
    assert!(older.turned_off && !older.every_installer);
}
