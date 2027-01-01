// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — a per-Machine device whose `Roomler` service an update left
//! unregistered gets it back.
//!
//! A major upgrade removes the old product first, and up to #5110 that removal
//! deletes the service: the removal is the old product's own, so an update FROM
//! such a release still does. The new product's `RegisterService` creates it
//! again, and it is
//! `Return="ignore"`: when it does not run or fails, the install goes on with no
//! service, or (SystemContext on) `EnableSystemContext` fails and the rollback
//! puts back the old files and no service. Nothing starts at the next boot
//! either, so the device stays offline until a person registers it by hand.
//!
//! ## Who knows what
//!
//! Once the service is gone, nothing on the machine says that it was there, and
//! its `Environment` (the SystemContext switch, an operator's kill switches)
//! went with it. The record of the last switch does not say it either: a
//! rollback runs a switch of its own, which finds no service. So the
//! updater reads the service BEFORE it starts the installer ([`ServiceBefore`])
//! and hands what it read to the watcher in one variable of the watcher's own
//! environment ([`BEFORE_ENV`]): no file, so no other account can write it, and
//! no value on a command line or in a log.
//!
//! ## The rules
//!
//! - **Never undo a person** ([`not_ours`]). Only a service that was registered
//!   and not disabled before the install is registered again, and not when the
//!   watcher saw it registered after the install and then removed. The off
//!   switch counts in the service's own `Environment` too, where a per-Machine
//!   device keeps it. A service somebody else registered meanwhile is only
//!   settled: its `Environment` and its mode are theirs ([`Tried::is_its_own`]).
//! - **Never race an uninstall.** While Windows Installer runs, a missing
//!   service is normal: the watcher waits, before every try, within
//!   [`INSTALLER_QUIET_BUDGET`] for all of them together. After it, another
//!   product's installs must not keep the device offline.
//!   Racing an INSTALL is harmless: `service install` rewrites an entry it finds
//!   in place, whichever of the two comes first (#3115), and says that it did,
//!   so nothing more is done to a service the install registered.
//! - **Only the installed binary registers it**: `roomlerd.exe` in the
//!   machine's own `Program Files\Roomler`, as the system names that folder.
//!   Never the path the watcher was handed, never its own staged copy, never a
//!   name looked up on `PATH`.
//! - **Every wait is bounded**: the installed `service install` waits a 1072 out
//!   within its own bound, and each child has a budget and is ended past it.
//!
//! Everything up to the OS calls is pure and runs in the tests on every OS
//! ([`RegisterHandle`] is the seam).

use super::{
    MissingService, NotDone, ServiceHandle, ServiceLook, ServiceSettle, ServiceVerdict,
    WATCHER_RELAUNCH_ENV, settle_service, stuck_install, watcher_relaunch_wanted,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What the updater read of the service, in the watcher's own environment. The
/// updater sets it, or removes one it inherited, at every spawn
/// ([`hand_over`]).
pub(crate) const BEFORE_ENV: &str = "ROOMLERD_WATCH_SERVICE_BEFORE";

/// The longest value handed on. Windows takes 32,767 characters for one
/// variable; past this the entries stay behind and the rest still goes.
const BEFORE_MAX: usize = 30_000;

/// The switch in the service's `Environment` that `enable-system-context` sets.
const SYSTEM_CONTEXT_SWITCH: &str = "ROOMLERD_ENABLE_SYSTEM_SWAP";

/// How long a missing service waits for Windows Installer to finish, all the
/// tries together.
pub(super) const INSTALLER_QUIET_BUDGET: Duration = Duration::from_secs(180);

/// Between two looks while it runs.
pub(super) const INSTALLER_POLL: Duration = Duration::from_secs(1);

/// How often the watcher asks the installed binary to register the service.
const MAX_REGISTERS: u32 = 3;

/// Between two of them: whatever refused the first one gets a moment.
const REGISTER_PAUSE: Duration = Duration::from_secs(10);

/// How long the watcher goes on asking for a file of ours that another program
/// has open, all its steps together ([`Patience`]).
const IN_USE_BUDGET: Duration = Duration::from_secs(300);

/// The service before the install, as the updater read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Before {
    Registered,
    /// Registered, with its start type set to disabled: somebody turned it off.
    Disabled,
    /// No such service, or one already marked for deletion.
    Absent,
    /// The SCM would not say.
    Unreadable,
}

/// What the updater hands the watcher ([`BEFORE_ENV`]).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServiceBefore {
    pub(crate) state: Before,
    /// SystemContext was on. `None`: its `Environment` could not be read.
    #[serde(default)]
    pub(crate) system_context: Option<bool>,
    /// The service's `Environment`, in order. `None`: it could not be read, or
    /// it is too large to hand on.
    #[serde(default)]
    pub(crate) environment: Option<Vec<(String, String)>>,
    /// [`WATCHER_RELAUNCH_ENV`] `=0` was in that `Environment`. An attended
    /// worker does not get the block, so neither does the watcher it starts.
    #[serde(default)]
    pub(crate) turned_off: bool,
    /// #5379 — and so was [`stuck_install::ONLY_OURS_ENV`] `=0`: a stuck install is
    /// ended as before, by ending every installer.
    #[serde(default)]
    pub(crate) every_installer: bool,
}

/// The names of the entries, never a value: an operator's entry may hold a
/// secret, and a `{:?}` ends up in a log.
impl std::fmt::Debug for ServiceBefore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceBefore")
            .field("state", &self.state)
            .field("system_context", &self.system_context)
            .field("environment", &self.environment.as_deref().map(names_of))
            .field("turned_off", &self.turned_off)
            .field("every_installer", &self.every_installer)
            .finish()
    }
}

fn names_of(entries: &[(String, String)]) -> String {
    entries
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

impl ServiceBefore {
    pub(crate) fn new(state: Before, environment: Option<Vec<(String, String)>>) -> Self {
        let system_context = environment.as_ref().map(|entries| {
            entries
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case(SYSTEM_CONTEXT_SWITCH) && v == "1")
        });
        let has = |is_it: &dyn Fn(&str, &str) -> bool| {
            environment.iter().flatten().any(|(n, v)| is_it(n, v))
        };
        let turned_off = has(&|n, v| {
            n.eq_ignore_ascii_case(WATCHER_RELAUNCH_ENV) && !watcher_relaunch_wanted(Some(v))
        });
        let every_installer = has(&|n, v| {
            n.eq_ignore_ascii_case(stuck_install::ONLY_OURS_ENV)
                && !stuck_install::only_ours_wanted(Some(v))
        });
        Self {
            state,
            system_context,
            environment,
            turned_off,
            every_installer,
        }
    }

    /// As [`BEFORE_ENV`]'s value, at most [`BEFORE_MAX`] characters. `None` only
    /// when it cannot be written at all, which reads as "nobody said".
    pub(crate) fn encode(&self) -> Option<String> {
        let whole = serde_json::to_string(self).ok()?;
        // UTF-16 units, which is what Windows counts.
        if whole.encode_utf16().count() <= BEFORE_MAX {
            return Some(whole);
        }
        serde_json::to_string(&Self {
            environment: None,
            ..self.clone()
        })
        .ok()
    }

    /// [`Self::encode`] back. A value nobody here wrote is no answer.
    pub(crate) fn decode(value: &str) -> Option<Self> {
        serde_json::from_str(value).ok()
    }
}

/// Give the watcher `cmd` starts what the updater read ([`ServiceBefore::encode`]),
/// or make sure it gets nothing: a value this process inherited says nothing
/// about this install.
pub(crate) fn hand_over(cmd: &mut std::process::Command, before: Option<&str>) {
    match before {
        Some(value) => cmd.env(BEFORE_ENV, value),
        None => cmd.env_remove(BEFORE_ENV),
    };
}

/// The verb that turns SystemContext on, as the record names it.
pub(super) const ENABLE: &str = "enable-system-context";

/// What is left of [`IN_USE_BUDGET`]: a step that found our file in use was not
/// made, so it is none of the tries, and it is made again while this lasts.
pub(super) struct Patience {
    left: Duration,
    /// The record has the first such step.
    said: bool,
}

impl Patience {
    pub(super) fn new() -> Self {
        Self {
            left: IN_USE_BUDGET,
            said: false,
        }
    }

    /// Whether to make `step` again, a pause later: another program had what it
    /// needs open (`why`), and it was asked for from `began` on. `step` gets the
    /// first of these answers and the end of the budget, and in between the record
    /// is written again (`None`): the step can start a worker, which goes by when
    /// that was ([`super::failed_lately`]).
    pub(super) fn again(
        &mut self,
        step: &str,
        why: &str,
        began: Duration,
        elapsed: &impl Fn() -> Duration,
        pause: &impl Fn(Duration),
        say: &mut impl FnMut(Option<String>),
    ) -> bool {
        if self.left.is_zero() {
            say(Some(format!(
                "{step}: not asked for any longer after {} s ({why})",
                IN_USE_BUDGET.as_secs()
            )));
            return false;
        }
        if !self.said {
            self.said = true;
            say(Some(format!("{step}: {why}; it is asked for again")));
        }
        pause(REGISTER_PAUSE);
        self.left = self.left.saturating_sub(elapsed().saturating_sub(began));
        say(None);
        true
    }
}

/// One try at registering the service, by the child that made it.
pub(super) struct Tried {
    /// How the child ended. `Err` is its own error, that it was ended at its
    /// budget, or that it was not started.
    pub(super) answer: Result<(), NotDone>,
    /// What it had said by then: it created the service (`true`), or found one
    /// and rewrote it in place (`false`). `None`: neither.
    pub(super) created: Option<bool>,
}

/// Why `answer`'s step was not made, when another program had the binary open.
pub(super) fn in_use(answer: &Result<(), NotDone>) -> Option<&str> {
    let not = answer.as_ref().err()?;
    not.in_use.then_some(not.why.as_str())
}

impl Tried {
    /// Whether the service that is there after this try is the one it
    /// registered. The child's own word decides, however it ended: one ended at
    /// its budget may have created the service first, and one that ended well
    /// may have found somebody else's. Without a word its exit code is all there
    /// is, and an error is no proof that it registered anything.
    fn is_its_own(&self) -> bool {
        self.created.unwrap_or(self.answer.is_ok())
    }
}

/// What registering asks of the host besides the service itself:
/// [`Registrar`] on Windows, a scripted host in the tests.
pub(super) trait RegisterHandle: ServiceHandle {
    /// Windows Installer runs an install, or an uninstall, on this machine.
    fn installer_running(&mut self) -> bool;
    /// Whether this process may create a service; `Err` carries the win32 code.
    fn may_create(&mut self) -> Result<(), u32>;
    /// The installed daemon, if it is there.
    fn installed_exe(&mut self) -> Option<PathBuf>;
    /// `<exe> service install --as-service`, bounded.
    fn register(&mut self, exe: &Path) -> Tried;
    /// Put `entries` back into the registered service's `Environment`.
    fn restore_environment(&mut self, entries: &[(String, String)]) -> Result<(), String>;
    /// `<exe> enable-system-context`, bounded: the switch, a restart, and the
    /// product's own record of the mode.
    fn enable_system_context(&mut self, exe: &Path) -> Result<(), NotDone>;
}

/// Why a missing service is not this watcher's to register, if it is not.
/// `seen` is every read since the installer ended.
fn not_ours(
    before: Option<&ServiceBefore>,
    wanted: bool,
    seen: &[ServiceLook],
) -> Option<&'static str> {
    if !wanted || before.is_some_and(|b| b.turned_off) {
        return Some("ROOMLERD_WATCHER_RELAUNCH=0 turned this off");
    }
    match before.map(|b| b.state) {
        None => return Some("nobody read whether it was registered before the install"),
        Some(Before::Unreadable) => return Some("it could not be read before the install"),
        Some(Before::Absent) => return Some("it was not registered before the install either"),
        Some(Before::Disabled) => return Some("it was disabled before the install"),
        Some(Before::Registered) => {}
    }
    seen.iter()
        .any(|look| look.registered())
        .then_some("it was registered after the install, and removed while the watcher looked on")
}

/// One step's answer, as the record keeps it.
pub(super) fn answered(step: &str, answer: &Result<(), impl std::fmt::Display>) -> String {
    match answer {
        Ok(()) => format!("{step}: done"),
        Err(e) => format!("{step}: {e}"),
    }
}

/// [`settle_service`] on a clock of its own.
pub(super) fn watch_service(
    name: &str,
    host: &mut impl RegisterHandle,
    elapsed: &impl Fn() -> Duration,
    pause: &impl Fn(Duration),
) -> ServiceSettle {
    let began = elapsed();
    settle_service(name, host, || elapsed().saturating_sub(began), pause)
}

/// Settle the per-Machine service, and register it first when the install left
/// none and it is this watcher's to register ([`not_ours`]). `keep` gets the
/// story so far after every step, so a watcher ended in the middle of one leaves
/// what it did. The second value is `None` when the service was not missing.
pub(super) fn settle_or_register(
    name: &str,
    host: &mut impl RegisterHandle,
    before: Option<&ServiceBefore>,
    wanted: bool,
    elapsed: impl Fn() -> Duration,
    pause: impl Fn(Duration),
    mut keep: impl FnMut(&MissingService),
) -> (ServiceSettle, Option<MissingService>) {
    let settled = watch_service(name, host, &elapsed, &pause);
    if settled.verdict != ServiceVerdict::NotInstalled {
        return (settled, None);
    }
    let mut missing = MissingService::default();
    // `None`: nothing new, and the record is written again ([`Patience::again`]).
    let mut step = |missing: &mut MissingService, said: Option<String>| {
        if let Some(said) = said {
            tracing::warn!(service = name, step = %said, "post-install: the per-Machine service was missing after the install");
            missing.steps.push(said);
        }
        keep(missing);
    };

    let ours = match (not_ours(before, wanted, &settled.seen), before) {
        (None, Some(before)) => before,
        (why, _) => {
            let why = why.unwrap_or("nobody read whether it was registered before the install");
            step(&mut missing, Some(format!("left as it is: {why}")));
            return (settled, Some(missing));
        }
    };

    let mut patience = Patience::new();
    let tries = register_again(host, &mut patience, &elapsed, &pause, |said| {
        step(&mut missing, said);
    });
    match tries {
        Tries::Failed => return (settled, Some(missing)),
        Tries::Registered(exe) => {
            missing.registered = true;
            keep_what_it_had(host, &exe, ours, &mut patience, &elapsed, &pause, |said| {
                step(&mut missing, said);
            });
        }
        Tries::SomebodyElses(how) => {
            missing.registered = true;
            step(
                &mut missing,
                Some(format!(
                    "{how}: its Environment and its SystemContext mode are left as they are"
                )),
            );
        }
    }
    (watch_service(name, host, &elapsed, &pause), Some(missing))
}

/// What [`register_again`] ended on.
enum Tries {
    /// No service, and why is in the steps.
    Failed,
    /// Registered by one of the tries, with this binary.
    Registered(PathBuf),
    /// Registered, and by none of the tries as far as they said: how it was
    /// found.
    SomebodyElses(String),
}

/// Have the installed binary register the service, at most [`MAX_REGISTERS`]
/// times, and tell its registration from somebody else's. A binary in use was
/// not asked, so that is none of them: it is asked again within `patience`.
fn register_again(
    host: &mut impl RegisterHandle,
    patience: &mut Patience,
    elapsed: &impl Fn() -> Duration,
    pause: &impl Fn(Duration),
    mut step: impl FnMut(Option<String>),
) -> Tries {
    const STEP: &str = "service install --as-service";
    let from = elapsed();
    let mut left = INSTALLER_QUIET_BUDGET;
    let mut tries = 0;
    loop {
        if registered_meanwhile(host, &mut left, elapsed, pause, &mut step) {
            let later = elapsed().saturating_sub(from).as_secs();
            return Tries::SomebodyElses(format!("registered by somebody else {later} s later"));
        }
        if let Err(code) = host.may_create() {
            step(Some(format!(
                "not registered: this watcher's account may not create a service (error {code}); \
                 run `roomlerd service install --as-service` from an elevated shell"
            )));
            return Tries::Failed;
        }
        let Some(exe) = host.installed_exe() else {
            step(Some(
                "not registered: the installed roomlerd.exe is not there".to_string(),
            ));
            return Tries::Failed;
        };
        let began = elapsed();
        let tried = host.register(&exe);
        if let Some(why) = in_use(&tried.answer) {
            if patience.again(STEP, why, began, elapsed, pause, &mut step) {
                continue;
            }
            return Tries::Failed;
        }
        step(Some(answered(STEP, &tried.answer)));
        // The service itself says whether it is there, not the exit code: a child
        // ended at its budget may have registered it. Where nobody can check, the
        // child's answer counts.
        let look = host.look();
        let unchecked =
            look == ServiceLook::Unreadable && (tried.answer.is_ok() || tried.created.is_some());
        if look.registered() || unchecked {
            return match tried.created {
                _ if tried.is_its_own() => Tries::Registered(exe),
                Some(_) => Tries::SomebodyElses("that try found it registered".to_string()),
                None => Tries::SomebodyElses(
                    "the service is there, and that try did not say that it registered it"
                        .to_string(),
                ),
            };
        }
        tries += 1;
        if tries == MAX_REGISTERS {
            return Tries::Failed;
        }
        pause(REGISTER_PAUSE);
    }
}

/// Whether the service is registered by now, which is somebody else's doing:
/// asked before every try. A missing service is final only once no installer
/// runs, so this waits for Windows Installer, within what is `left` of
/// [`INSTALLER_QUIET_BUDGET`].
fn registered_meanwhile(
    host: &mut impl RegisterHandle,
    left: &mut Duration,
    elapsed: &impl Fn() -> Duration,
    pause: &impl Fn(Duration),
    step: &mut impl FnMut(Option<String>),
) -> bool {
    let from = elapsed();
    let had = *left;
    loop {
        // Asked in this order: a service that is missing after "no installer
        // runs" was registered by none.
        let running = host.installer_running();
        let waited = elapsed().saturating_sub(from);
        *left = had.saturating_sub(waited);
        if host.look().registered() {
            return true;
        }
        if !running {
            // Asking takes its milliseconds: that is no wait.
            if waited.as_secs() > 0 {
                step(Some(format!(
                    "waited {} s for Windows Installer",
                    waited.as_secs()
                )));
            }
            return false;
        }
        if left.is_zero() {
            // Said by the try that used the last of it up.
            if !had.is_zero() {
                step(Some(format!(
                    "Windows Installer still ran {} s later; waiting no longer",
                    waited.as_secs()
                )));
            }
            return false;
        }
        pause(INSTALLER_POLL);
    }
}

/// The registered service gets back what the removed one had: its whole
/// `Environment`, then SystemContext through the verb the MSI uses, which
/// restarts the service and leaves the product's record saying ON (a rollback
/// had written OFF over it). The MSI's own carry leaves the entries the
/// installer owns to the installer's actions; here nothing runs after this but
/// that verb, so every entry comes back as the live service had it. The verb of
/// a binary in use is asked for again within `patience`; a person's own switch
/// needs the same binary.
fn keep_what_it_had(
    host: &mut impl RegisterHandle,
    exe: &Path,
    before: &ServiceBefore,
    patience: &mut Patience,
    elapsed: &impl Fn() -> Duration,
    pause: &impl Fn(Duration),
    mut step: impl FnMut(Option<String>),
) {
    match before.environment.as_deref() {
        Some([]) => {}
        Some(entries) => {
            let answer = host.restore_environment(entries);
            step(Some(answered(
                &format!("its Environment put back ({})", names_of(entries)),
                &answer,
            )));
        }
        None => step(Some(
            "its Environment before the install is not known: none put back".to_string(),
        )),
    }
    match before.system_context {
        Some(true) => loop {
            let began = elapsed();
            let answer = host.enable_system_context(exe);
            match in_use(&answer) {
                Some(why) if patience.again(ENABLE, why, began, elapsed, pause, &mut step) => {}
                Some(_) => break,
                None => {
                    step(Some(answered(ENABLE, &answer)));
                    break;
                }
            }
        },
        Some(false) => {}
        None => step(Some(
            "its SystemContext mode before the install is not known".to_string(),
        )),
    }
}

#[cfg(all(target_os = "windows", test))]
pub(super) use on_windows::longest_after_the_verdict;
#[cfg(target_os = "windows")]
pub(crate) use on_windows::read_before;
#[cfg(target_os = "windows")]
pub(super) use on_windows::{Registrar, handed_over, last_switch};

#[cfg(target_os = "windows")]
mod on_windows {
    use super::super::rolled_back_mode::{LastSwitch, ModeHandle, Recorded};
    use super::super::{ScmService, run_and_read, run_bounded, win32_code};
    use super::*;
    use crate::win_service::system_context_attempt as attempt;
    use crate::win_service::{self, Registration, environment, lifecycle};
    use std::process::Stdio;
    use windows_service::service::{ServiceAccess, ServiceStartType};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    /// `service install --as-service` by its own bounds: a legacy service to
    /// retire, then a 1072 to wait out ([`lifecycle::MARKED_WAIT_BOUND`] covers
    /// either), and room for a scanner to look at a fresh file.
    const REGISTER_BUDGET: Duration = lifecycle::MARKED_WAIT_BOUND
        .saturating_mul(2)
        .saturating_add(Duration::from_secs(30));

    /// `enable-system-context` by its own: it waits 120 s for the stop and
    /// 120 s for the start (`DEFAULT_RESTART_TIMEOUT_SECS`, `app.rs`).
    const ENABLE_BUDGET: Duration = Duration::from_secs(270);

    /// Either child can start the service, and the record is written right before
    /// it. The worker that comes up reads that as moments ago
    /// ([`super::super::failed_lately`]) only while no child has as long as the
    /// updater's cooldown, what is asked for a file in use before it included: the
    /// binary, and the record of the last switch.
    const _: () = {
        let cooldown = crate::updater::STARTUP_UPDATE_COOLDOWN.as_secs();
        let asks = 2 * super::super::HELD_WAIT.as_secs();
        assert!(REGISTER_BUDGET.as_secs() + asks < cooldown);
        assert!(ENABLE_BUDGET.as_secs() + asks < cooldown);
    };

    /// The per-Machine service as it is now, for the watcher of the install that
    /// is about to start.
    pub(crate) fn read_before() -> ServiceBefore {
        let before = read_now();
        tracing::info!(?before, "the per-Machine service before the install");
        before
    }

    fn read_now() -> ServiceBefore {
        let state = read_state();
        let environment = match state {
            Before::Registered | Before::Disabled => environment::read_service_env()
                .inspect_err(|e| {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "could not read the service's Environment"
                    );
                })
                .ok(),
            Before::Absent | Before::Unreadable => None,
        };
        ServiceBefore::new(state, environment)
    }

    /// The longest the watcher works on a service after the verdict on the
    /// install: one that is missing, or one in the wrong mode, never both.
    #[cfg(test)]
    pub(in super::super) fn longest_after_the_verdict() -> Duration {
        use super::super::{HELD_WAIT, SERVICE_SETTLE_BUDGET};
        // The last ask begins while something is left, and one more ends it.
        let in_use = IN_USE_BUDGET + REGISTER_PAUSE + HELD_WAIT * 2;
        let enable = HELD_WAIT + ENABLE_BUDGET;
        // Each settle can wait for an install that runs (#5196).
        let settle = SERVICE_SETTLE_BUDGET + INSTALLER_QUIET_BUDGET;
        let both = settle * 2 + INSTALLER_QUIET_BUDGET + in_use + enable;
        let registers = (HELD_WAIT + REGISTER_BUDGET) * MAX_REGISTERS;
        let missing = both + registers + REGISTER_PAUSE * (MAX_REGISTERS - 1);
        // The record of the last switch, when the verdict is known and at the end.
        let mode = both + HELD_WAIT * 2;
        missing.max(mode)
    }

    /// The product's record of the last SystemContext switch, as
    /// `keep-system-context` trusts it.
    pub(in super::super) fn last_switch() -> Recorded {
        recorded(attempt::read_last_private())
    }

    /// What a read of that record says. One that another program has open is
    /// apart from one that is not there or not to be trusted.
    pub(super) fn recorded(read: std::io::Result<Option<attempt::Attempt>>) -> Recorded {
        let last = match read {
            Ok(last) => last,
            Err(e) if roomler_node_core::no_wait::is_held(&e) => {
                tracing::warn!(error = %e, "the record of the last SystemContext switch is in use");
                return Recorded::InUse;
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not read the record of the last SystemContext switch");
                None
            }
        };
        Recorded::Is(last.and_then(|last| {
            let at = chrono::DateTime::parse_from_rfc3339(&last.ts).ok()?;
            Some(LastSwitch {
                turned_off: attempt::last_switched_off(&last),
                at_unix: at.timestamp(),
            })
        }))
    }

    fn read_state() -> Before {
        let name = win_service::resolved_service_name();
        match win_service::registration(name) {
            Registration::Absent | Registration::MarkedForDelete => Before::Absent,
            Registration::Unknown(_) => Before::Unreadable,
            Registration::Registered if win_service::marked_for_delete(name) == Some(true) => {
                Before::Absent
            }
            Registration::Registered => match start_type(name) {
                Some(ServiceStartType::Disabled) => Before::Disabled,
                Some(_) => Before::Registered,
                None => Before::Unreadable,
            },
        }
    }

    fn start_type(name: &str) -> Option<ServiceStartType> {
        let manager =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
        let service = manager
            .open_service(name, ServiceAccess::QUERY_CONFIG)
            .ok()?;
        service.query_config().ok().map(|c| c.start_type)
    }

    /// What this watcher's updater read, if it said.
    pub(in super::super) fn handed_over() -> Option<ServiceBefore> {
        ServiceBefore::decode(&std::env::var(BEFORE_ENV).ok()?)
    }

    /// The machine's SCM, and the binary the install laid down.
    pub(in super::super) struct Registrar {
        scm: ScmService,
        /// Zero with [`stuck_install::ONLY_OURS_ENV`] `=0`.
        start_waits: Duration,
    }

    impl Registrar {
        pub(in super::super) fn of(scm: ScmService, before: Option<&ServiceBefore>) -> Self {
            let here = std::env::var(stuck_install::ONLY_OURS_ENV).ok();
            let as_before = !stuck_install::only_ours_wanted(here.as_deref())
                || before.is_some_and(|b| b.every_installer);
            Self {
                scm,
                start_waits: if as_before {
                    Duration::ZERO
                } else {
                    INSTALLER_QUIET_BUDGET
                },
            }
        }
    }

    impl ServiceHandle for Registrar {
        fn look(&mut self) -> ServiceLook {
            self.scm.look()
        }

        fn start(&mut self) -> Result<(), u32> {
            self.scm.start()
        }

        fn start_waits(&self) -> Duration {
            self.start_waits
        }

        fn install_runs(&mut self) -> bool {
            self.installer_running()
        }
    }

    impl RegisterHandle for Registrar {
        fn installer_running(&mut self) -> bool {
            crate::daemon_error::windows_installer_running()
        }

        fn may_create(&mut self) -> Result<(), u32> {
            ServiceManager::local_computer(
                None::<&str>,
                ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
            )
            .map(|_| ())
            .map_err(|e| win32_code(&e).unwrap_or(u32::MAX))
        }

        fn installed_exe(&mut self) -> Option<PathBuf> {
            crate::updater::install_dir_with_name(
                crate::updater::WindowsInstallFlavour::PerMachine,
                crate::updater::INSTALL_FOLDER_NAME,
            )
            .map(|dir| dir.join("roomlerd.exe"))
            .filter(|exe| exe.is_absolute() && exe.is_file())
        }

        fn register(&mut self, exe: &Path) -> Tried {
            let (answer, said) = run_and_read(
                exe,
                &["service", "install", "--as-service"],
                REGISTER_BUDGET,
                Stdio::piped(),
            );
            Tried {
                answer,
                created: lifecycle::Registered::created_in(&said),
            }
        }

        fn restore_environment(&mut self, entries: &[(String, String)]) -> Result<(), String> {
            environment::put_back(entries).map_err(|e| format!("{e:#}"))
        }

        fn enable_system_context(&mut self, exe: &Path) -> Result<(), NotDone> {
            run_bounded(exe, &[attempt::ENABLE_COMMAND], ENABLE_BUDGET)
        }
    }

    impl ModeHandle for Registrar {
        fn service_now(&mut self) -> ServiceBefore {
            read_now()
        }

        fn last_switch(&mut self) -> Recorded {
            last_switch()
        }
    }
}

#[cfg(test)]
#[path = "missing_service_tests.rs"]
mod tests;
