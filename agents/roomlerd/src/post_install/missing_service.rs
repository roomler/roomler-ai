// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5098 — a per-Machine device whose `Roomler` service an update left
//! unregistered gets it back.
//!
//! A major upgrade removes the old product first, and that removal deletes the
//! service. The new product's `RegisterService` creates it again, and it is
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
//! rollback runs `disable-system-context`, which writes OFF over it. So the
//! updater reads the service BEFORE it starts the installer ([`ServiceBefore`])
//! and hands what it read to the watcher in one variable of the watcher's own
//! environment ([`BEFORE_ENV`]): no file, so no other account can write it, and
//! no value on a command line or in a log.
//!
//! ## The rules
//!
//! - **Never undo a person** ([`not_ours`]). Only a service that was registered
//!   and not disabled before the install is registered again, and not when the
//!   watcher saw it registered after the install and then removed.
//! - **Never race an uninstall.** While Windows Installer runs, a missing
//!   service is normal: the watcher waits, within [`INSTALLER_QUIET_BUDGET`].
//!   After it, another product's installs must not keep the device offline.
//!   Racing an INSTALL is harmless: `service install` rewrites an entry it finds
//!   in place, whichever of the two comes first (#3115).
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
    MissingService, ServiceHandle, ServiceLook, ServiceSettle, ServiceVerdict, settle_service,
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

/// How long a missing service waits for Windows Installer to finish.
const INSTALLER_QUIET_BUDGET: Duration = Duration::from_secs(180);

/// Between two looks while it runs.
const INSTALLER_POLL: Duration = Duration::from_secs(1);

/// How often the watcher asks the installed binary to register the service.
const MAX_REGISTERS: u32 = 3;

/// Between two of them: whatever refused the first one gets a moment.
const REGISTER_PAUSE: Duration = Duration::from_secs(10);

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
}

/// The names of the entries, never a value: an operator's entry may hold a
/// secret, and a `{:?}` ends up in a log.
impl std::fmt::Debug for ServiceBefore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceBefore")
            .field("state", &self.state)
            .field("system_context", &self.system_context)
            .field("environment", &self.environment.as_deref().map(names_of))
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
        Self {
            state,
            system_context,
            environment,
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
    fn register(&mut self, exe: &Path) -> Result<(), String>;
    /// Put `entries` back into the registered service's `Environment`.
    fn restore_environment(&mut self, entries: &[(String, String)]) -> Result<(), String>;
    /// `<exe> enable-system-context`, bounded: the switch, a restart, and the
    /// product's own record of the mode.
    fn enable_system_context(&mut self, exe: &Path) -> Result<(), String>;
}

/// Why a missing service is not this watcher's to register, if it is not.
/// `seen` is every read since the installer ended.
fn not_ours(
    before: Option<&ServiceBefore>,
    wanted: bool,
    seen: &[ServiceLook],
) -> Option<&'static str> {
    if !wanted {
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
fn answered(step: &str, answer: &Result<(), String>) -> String {
    match answer {
        Ok(()) => format!("{step}: done"),
        Err(e) => format!("{step}: {e}"),
    }
}

/// [`settle_service`] on a clock of its own.
fn watch_service(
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
    let mut step = |missing: &mut MissingService, said: String| {
        tracing::warn!(service = name, step = %said, "post-install: the per-Machine service was missing after the install");
        missing.steps.push(said);
        keep(missing);
    };

    let ours = match (not_ours(before, wanted, &settled.seen), before) {
        (None, Some(before)) => before,
        (why, _) => {
            let why = why.unwrap_or("nobody read whether it was registered before the install");
            step(&mut missing, format!("left as it is: {why}"));
            return (settled, Some(missing));
        }
    };

    // A missing service is final only once no installer runs. Asked in this
    // order: a service that is missing after "no installer runs" was registered
    // by none.
    let from = elapsed();
    loop {
        let running = host.installer_running();
        let waited = elapsed().saturating_sub(from);
        if host.look().registered() {
            missing.registered = true;
            step(
                &mut missing,
                format!("registered by somebody else {} s later", waited.as_secs()),
            );
            return (watch_service(name, host, &elapsed, &pause), Some(missing));
        }
        if !running {
            if !waited.is_zero() {
                step(
                    &mut missing,
                    format!("waited {} s for Windows Installer", waited.as_secs()),
                );
            }
            break;
        }
        if waited >= INSTALLER_QUIET_BUDGET {
            step(
                &mut missing,
                format!(
                    "Windows Installer still ran {} s later; waiting no longer",
                    waited.as_secs()
                ),
            );
            break;
        }
        pause(INSTALLER_POLL);
    }

    if let Err(code) = host.may_create() {
        step(
            &mut missing,
            format!(
                "not registered: this watcher's account may not create a service (error {code}); \
                 run `roomlerd service install --as-service` from an elevated shell"
            ),
        );
        return (settled, Some(missing));
    }

    let mut registered_with = None;
    for attempt in 1..=MAX_REGISTERS {
        if attempt > 1 {
            pause(REGISTER_PAUSE);
        }
        let Some(exe) = host.installed_exe() else {
            step(
                &mut missing,
                "not registered: the installed roomlerd.exe is not there".to_string(),
            );
            break;
        };
        let answer = host.register(&exe);
        step(
            &mut missing,
            answered("service install --as-service", &answer),
        );
        // The service itself decides, not the exit code: a child ended at its
        // budget may have registered it, and an answer nobody can check counts.
        let look = host.look();
        if look.registered() || (answer.is_ok() && look == ServiceLook::Unreadable) {
            missing.registered = true;
            registered_with = Some(exe);
            break;
        }
    }
    let Some(exe) = registered_with else {
        return (settled, Some(missing));
    };
    keep_what_it_had(host, &exe, ours, |said| step(&mut missing, said));
    (watch_service(name, host, &elapsed, &pause), Some(missing))
}

/// The registered service gets back what the removed one had: its whole
/// `Environment`, as the MSI's own carry puts it back, then SystemContext
/// through the verb the MSI uses, which restarts the service and leaves the
/// product's record saying ON (a rollback had written OFF over it).
fn keep_what_it_had(
    host: &mut impl RegisterHandle,
    exe: &Path,
    before: &ServiceBefore,
    mut step: impl FnMut(String),
) {
    match before.environment.as_deref() {
        Some([]) => {}
        Some(entries) => {
            let answer = host.restore_environment(entries);
            step(answered(
                &format!("its Environment put back ({})", names_of(entries)),
                &answer,
            ));
        }
        None => step("its Environment before the install is not known: none put back".to_string()),
    }
    match before.system_context {
        Some(true) => {
            let answer = host.enable_system_context(exe);
            step(answered("enable-system-context", &answer));
        }
        Some(false) => {}
        None => step("its SystemContext mode before the install is not known".to_string()),
    }
}

#[cfg(target_os = "windows")]
pub(crate) use on_windows::read_before;
#[cfg(target_os = "windows")]
pub(super) use on_windows::{Registrar, handed_over};

#[cfg(target_os = "windows")]
mod on_windows {
    use super::super::{ScmService, run_bounded, win32_code};
    use super::*;
    use crate::win_service::{self, Registration, environment, lifecycle};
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

    /// The per-Machine service as it is now, for the watcher of the install that
    /// is about to start.
    pub(crate) fn read_before() -> ServiceBefore {
        let state = read_state();
        let environment = match state {
            Before::Registered | Before::Disabled => environment::read_service_env()
                .inspect_err(|e| {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "could not read the service's Environment before the install"
                    );
                })
                .ok(),
            Before::Absent | Before::Unreadable => None,
        };
        let before = ServiceBefore::new(state, environment);
        tracing::info!(?before, "the per-Machine service before the install");
        before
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
        pub(in super::super) scm: ScmService,
    }

    impl ServiceHandle for Registrar {
        fn look(&mut self) -> ServiceLook {
            self.scm.look()
        }

        fn start(&mut self) -> Result<(), u32> {
            self.scm.start()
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

        fn register(&mut self, exe: &Path) -> Result<(), String> {
            run_bounded(
                exe,
                &["service", "install", "--as-service"],
                REGISTER_BUDGET,
            )
        }

        fn restore_environment(&mut self, entries: &[(String, String)]) -> Result<(), String> {
            environment::put_back(entries).map_err(|e| format!("{e:#}"))
        }

        fn enable_system_context(&mut self, exe: &Path) -> Result<(), String> {
            run_bounded(
                exe,
                &[win_service::system_context_attempt::ENABLE_COMMAND],
                ENABLE_BUDGET,
            )
        }
    }
}

#[cfg(test)]
#[path = "missing_service_tests.rs"]
mod tests;
