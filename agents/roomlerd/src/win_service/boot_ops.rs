// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5133 — the next boot never deletes one of our files for a replacement that is
//! not there any more.
//!
//! A per-Machine update over a held file ends 3010 and leaves two operations for
//! the boot: delete `roomlerd.exe`, then rename Windows Installer's own copy
//! (`TBM….tmp`, in the install folder) onto it. That can be weeks away. Whatever
//! removes the copy meanwhile, a cleanup tool for one, leaves the delete alone, and
//! after the boot there is no `roomlerd.exe` and nothing on the device to put one
//! back. The MSI cannot see that: it is over by then. So the service host looks,
//! when it starts, every [`LOOK_EVERY`], and when it stops, which is also right
//! before a restart of Windows, and takes such a delete out.
//!
//! It only ever takes a delete out ([`pending_ops::plan_copy_gone`]):
//!
//! - of one of the seven programs and libraries of the per-Machine product, at its
//!   path in the machine's own `Program Files\Roomler`, compared whole;
//! - that a rename of Windows Installer's own copy was to follow, and only once that
//!   copy is gone. A delete that nothing follows is left alone: nothing shows whose
//!   it is, and to delete the file can be what somebody wants. One the installer
//!   itself leaves is the installer's to take out (#4196, #5128);
//! - while the product is installed, and never while Windows Installer runs: it
//!   writes these operations one after the other, and an uninstall needs its deletes.
//!
//! The value is written only over what was read ([`boot_values::rewrite`]), as the
//! MSI's own actions do, by the same code (`crates/boot-ops`).
//!
//! The looks by the clock also remove a copy that nothing pending names any more
//! (#5131, [`left_copies`]).

use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{KEY_QUERY_VALUE, KEY_SET_VALUE};

use roomler_boot_ops::boot_values::{self, Change, Line, Stored};
use roomler_boot_ops::pending_ops;

use left_copies::{Folder, LeftCopies};

mod left_copies;

/// How often the host looks while it runs. A look with nothing pending for our
/// files and no copy in the install folder is two registry reads and the listing
/// of that folder.
const LOOK_EVERY: Duration = Duration::from_secs(60 * 60);

/// How soon it looks again where Windows Installer ran: an update starts this
/// service while it still does. And where it has found a copy that nothing needs,
/// which goes only when a second look finds it so.
const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// What the machine says, in the order [`look`] asks.
trait Machine {
    /// Both values as they are stored, empty where one is not there; `None` where
    /// one cannot be read as operations.
    fn pending(&self) -> Option<[Vec<u16>; 2]>;
    fn gone(&self, copy: &str) -> bool;
    fn installer_runs(&self) -> bool;
    fn product_installed(&self) -> bool;
    /// Take those deletes out, and say so.
    fn take_out(&self, files: &[String]);
}

/// Whether an install may be running, by what opening Windows Installer's mutex
/// answered. Only "no such mutex" is no: a wrong no writes in the middle of an
/// install, a wrong yes looks again a minute later.
fn may_run(mutex: Result<(), u32>) -> bool {
    mutex != Err(ERROR_FILE_NOT_FOUND)
}

/// What one look came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// No delete of ours waits for a copy that is gone.
    Nothing,
    /// One does, and an install runs: its end may say otherwise.
    InstallerRuns,
    /// One does, and no per-Machine product is installed: the delete is wanted.
    NotInstalled,
    /// One does, and it has to go.
    TakeOut,
}

fn look(machine: &impl Machine, files: &[String]) -> Look {
    let Some(values) = machine.pending() else {
        return Look::Nothing;
    };
    let lost = [(0, 1), (1, 0)].into_iter().any(|(at, other)| {
        pending_ops::plan_copy_gone(&values[at], &values[other], files, |copy| {
            machine.gone(copy)
        })
        .is_ok_and(|plan| plan.rewritten.is_some())
    });
    if !lost {
        Look::Nothing
    } else if machine.installer_runs() {
        Look::InstallerRuns
    } else if !machine.product_installed() {
        Look::NotInstalled
    } else {
        Look::TakeOut
    }
}

/// This machine.
struct Here;

impl Machine for Here {
    fn pending(&self) -> Option<[Vec<u16>; 2]> {
        let key = boot_values::session_manager(KEY_QUERY_VALUE).ok()?;
        let read = |value| match boot_values::read(&key, value) {
            Ok(Stored::Units(units)) => Some(units),
            // Two nulls: a value with no operation.
            Ok(Stored::Absent) => Some(vec![0, 0]),
            Ok(Stored::Foreign(_)) | Err(_) => None,
        };
        let [first, second] = pending_ops::VALUES;
        Some([read(first)?, read(second)?])
    }

    fn gone(&self, copy: &str) -> bool {
        pending_ops::is_gone(copy)
    }

    fn installer_runs(&self) -> bool {
        may_run(crate::daemon_error::windows_installer_mutex())
    }

    fn product_installed(&self) -> bool {
        crate::install_detect::enumerate_installed_products()
            .iter()
            .any(|product| product.flavour == crate::install_detect::Flavour::PerMachine)
    }

    fn take_out(&self, files: &[String]) {
        take_out(self, files);
    }
}

/// The files looked after, by their paths in the per-Machine install folder.
fn files_in(folder: &Path) -> Vec<String> {
    crate::held_files::PROGRAM_FILES
        .iter()
        .map(|name| folder.join(name).display().to_string())
        .collect()
}

fn files_here() -> Vec<String> {
    crate::updater::install_dir_with_name(
        crate::updater::WindowsInstallFlavour::PerMachine,
        crate::updater::INSTALL_FOLDER_NAME,
    )
    .map(|folder| files_in(&folder))
    .unwrap_or_default()
}

/// Take the deletes out of both values, and say so.
fn take_out(machine: &Here, files: &[String]) {
    let key = match boot_values::session_manager(KEY_QUERY_VALUE | KEY_SET_VALUE) {
        Ok(key) => key,
        Err(rc) => {
            tracing::warn!(
                rc,
                "the next restart of Windows deletes a file of ours, and the operation could not be opened to take it out"
            );
            return;
        }
    };
    let [first, second] = pending_ops::VALUES;
    for (value, beside) in [(first, second), (second, first)] {
        let say = &mut |about, line: String| match about {
            Line::Event => tracing::warn!("pending for the boot: {line}"),
            Line::State => tracing::info!("pending for the boot: {line}"),
        };
        boot_values::rewrite(&key, value, "holds nothing to take out", say, |stored| {
            let other = match boot_values::read(&key, beside) {
                Ok(Stored::Units(units)) => units,
                Ok(Stored::Absent) => vec![0, 0],
                // Not to be read: the plan refuses it, and nothing is written.
                Ok(Stored::Foreign(_)) | Err(_) => Vec::new(),
            };
            let plan =
                pending_ops::plan_copy_gone(stored, &other, files, |copy| machine.gone(copy))?;
            // The last look before the write: an install that has begun since
            // has its own say.
            let runs = plan.rewritten.is_some() && machine.installer_runs();
            Ok(Change {
                said: plan
                    .dropped
                    .iter()
                    .filter(|_| !runs)
                    .map(|file| {
                        format!(
                            "took the delete of {file} out of {value}: the file that was to replace it is gone"
                        )
                    })
                    .collect(),
                left: pending_ops::operations(stored)?.len() - plan.dropped.len(),
                rewritten: plan.rewritten.filter(|_| !runs),
            })
        });
    }
}

/// The host's looks: one at the first [`BootOps::tick`], then by the clock.
pub(super) struct BootOps {
    files: Vec<String>,
    copies: LeftCopies,
    next: Instant,
}

impl BootOps {
    pub(super) fn new() -> Self {
        Self {
            files: files_here(),
            copies: LeftCopies::default(),
            next: Instant::now(),
        }
    }

    /// Called from the supervisor's loop: nothing until the next look is due.
    pub(super) fn tick(&mut self) {
        self.tick_at(Instant::now(), &Here);
    }

    fn tick_at(&mut self, now: Instant, machine: &impl Folder) {
        if now >= self.next {
            let operations = self.look_on(machine);
            self.next = now + operations.min(self.copies.look(now, machine));
        }
    }

    /// One look at what waits for the boot, now, as the host stops. Not at the
    /// copies nothing waits for: they take two looks, and there is no hurry.
    pub(super) fn look(&self) {
        self.look_on(&Here);
    }

    /// One look, and how long until the next.
    fn look_on(&self, machine: &impl Machine) -> Duration {
        match look(machine, &self.files) {
            Look::Nothing => LOOK_EVERY,
            Look::InstallerRuns => LOOK_AGAIN,
            Look::NotInstalled => {
                tracing::info!(
                    "a file of ours is to be deleted at the next restart of Windows, and no per-Machine product is installed: left as it is"
                );
                LOOK_EVERY
            }
            Look::TakeOut => {
                machine.take_out(&self.files);
                LOOK_EVERY
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::left_copies::{LeftCopy, Removed};
    use super::*;
    use std::cell::RefCell;

    const FOLDER: &str = r"C:\Program Files\Roomler";

    fn units(text: &str) -> Vec<u16> {
        text.replace('|', "\0").encode_utf16().collect()
    }

    /// What a held update leaves for `name`, and what it means once the copy is gone.
    fn pair(name: &str) -> Vec<u16> {
        units(&format!(
            r"*1\??\{FOLDER}\{name}||*1\??\{FOLDER}\TBM54C2.tmp|*1\??\{FOLDER}\{name}||"
        ))
    }

    struct Fake {
        pending: Option<[Vec<u16>; 2]>,
        gone: bool,
        installer_runs: bool,
        product: bool,
        asked: RefCell<Vec<&'static str>>,
    }

    impl Fake {
        fn new(pending: Vec<u16>) -> Self {
            Self {
                pending: Some([pending, vec![0, 0]]),
                gone: true,
                installer_runs: false,
                product: true,
                asked: RefCell::default(),
            }
        }
    }

    impl Machine for Fake {
        fn pending(&self) -> Option<[Vec<u16>; 2]> {
            self.pending.clone()
        }
        fn gone(&self, copy: &str) -> bool {
            assert_eq!(copy, format!(r"{FOLDER}\tbm54c2.tmp").to_lowercase());
            self.gone
        }
        fn installer_runs(&self) -> bool {
            self.asked.borrow_mut().push("installer");
            self.installer_runs
        }
        fn product_installed(&self) -> bool {
            self.asked.borrow_mut().push("product");
            self.product
        }
        fn take_out(&self, _files: &[String]) {
            self.asked.borrow_mut().push("take out");
        }
    }

    /// A folder with no copy in it.
    impl Folder for Fake {
        fn copies(&self) -> Vec<LeftCopy> {
            self.asked.borrow_mut().push("copies");
            Vec::new()
        }
        fn install_suspended(&self) -> bool {
            unreachable!("there is no copy to ask it for")
        }
        fn remove(&self, _copy: &LeftCopy, _still: impl FnOnce() -> bool) -> Removed {
            unreachable!("there is no copy to remove")
        }
    }

    fn files() -> Vec<String> {
        files_in(Path::new(FOLDER))
    }

    #[test]
    fn a_delete_goes_only_with_its_copy_and_only_while_the_product_is_there() {
        for name in crate::held_files::PROGRAM_FILES {
            assert_eq!(look(&Fake::new(pair(name)), &files()), Look::TakeOut);
        }
        let there = Fake {
            gone: false,
            ..Fake::new(pair("roomlerd.exe"))
        };
        assert_eq!(look(&there, &files()), Look::Nothing);
        let running = Fake {
            installer_runs: true,
            ..Fake::new(pair("roomlerd.exe"))
        };
        assert_eq!(look(&running, &files()), Look::InstallerRuns);
        // An uninstall that waits for its restart.
        let removed = Fake {
            product: false,
            ..Fake::new(pair("roomlerd.exe"))
        };
        assert_eq!(look(&removed, &files()), Look::NotInstalled);
    }

    /// The common case is that nothing waits for the boot, or nothing of ours: then
    /// nobody is asked anything.
    #[test]
    fn a_look_that_finds_nothing_asks_no_further() {
        let lone = units(&format!(r"\??\{FOLDER}\roomlerd.exe|||"));
        let theirs = units(r"\??\C:\Temp\a.tmp||\??\C:\Temp\b|\??\C:\Temp\c||");
        for pending in [
            Some([vec![0, 0], vec![0, 0]]),
            Some([theirs, vec![0, 0]]),
            // Nothing follows it, so it is not known to be Windows Installer's.
            Some([lone, vec![0, 0]]),
            // One of the two cannot be read: neither is touched.
            Some([pair("roomlerd.exe"), Vec::new()]),
            None,
        ] {
            let fake = Fake {
                pending,
                ..Fake::new(Vec::new())
            };
            assert_eq!(look(&fake, &files()), Look::Nothing);
            assert!(fake.asked.borrow().is_empty());
        }
    }

    /// An answer that is not known is "it may run": a write in the middle of an
    /// install costs more than another look.
    #[test]
    fn only_no_such_mutex_says_that_no_install_runs() {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_NOT_ENOUGH_MEMORY,
        };
        assert!(!may_run(Err(ERROR_FILE_NOT_FOUND)));
        assert!(may_run(Ok(())));
        for unclear in [
            ERROR_ACCESS_DENIED,
            ERROR_INVALID_HANDLE,
            ERROR_NOT_ENOUGH_MEMORY,
            0,
        ] {
            assert!(may_run(Err(unclear)), "{unclear}");
        }
    }

    /// The first tick looks, then one an hour does, or a minute after an install
    /// was running: a copy that goes missing in between costs its delete then.
    #[test]
    fn the_host_looks_at_its_start_and_then_by_the_clock() {
        let start = Instant::now();
        let mut ops = BootOps {
            files: files(),
            copies: LeftCopies::default(),
            next: start,
        };
        let mut machine = Fake {
            gone: false,
            ..Fake::new(pair("roomlerd.exe"))
        };
        let took = |machine: &Fake| {
            let mut asked = machine.asked.borrow_mut();
            asked.drain(..).any(|what| what == "take out")
        };
        ops.tick_at(start, &machine);
        assert!(!took(&machine));
        // The copy goes, and nobody looks before the hour is over.
        machine.gone = true;
        ops.tick_at(start + LOOK_EVERY - LOOK_AGAIN, &machine);
        assert!(machine.asked.borrow().is_empty());
        machine.installer_runs = true;
        ops.tick_at(start + LOOK_EVERY, &machine);
        assert!(!took(&machine));
        machine.installer_runs = false;
        ops.tick_at(start + LOOK_EVERY + LOOK_AGAIN / 2, &machine);
        assert!(!took(&machine));
        ops.tick_at(start + LOOK_EVERY + LOOK_AGAIN, &machine);
        assert!(took(&machine));
        // And the first tick of a host that finds it so.
        let mut again = BootOps {
            files: files(),
            copies: LeftCopies::default(),
            next: start,
        };
        again.tick_at(start, &machine);
        assert!(took(&machine));
    }

    /// #5131 — the look by the clock is also at the copies in the folder. The one as
    /// the host stops is not, so it takes no longer than it did.
    #[test]
    fn only_the_looks_by_the_clock_are_at_the_copies() {
        let start = Instant::now();
        let mut ops = BootOps {
            files: files(),
            copies: LeftCopies::default(),
            next: start,
        };
        let machine = Fake::new(vec![0, 0]);
        ops.look_on(&machine);
        assert!(machine.asked.borrow().is_empty());
        ops.tick_at(start, &machine);
        assert_eq!(*machine.asked.borrow(), ["copies"]);
        assert_eq!(ops.next, start + LOOK_EVERY);
    }

    /// The paths are the machine's `Program Files`, whole, so no other folder's file
    /// of that name is ours.
    #[test]
    fn the_files_are_those_of_the_per_machine_folder() {
        let files = files_here();
        assert_eq!(files.len(), crate::held_files::PROGRAM_FILES.len());
        assert!(files[0].ends_with(r"\Roomler\roomlerd.exe"), "{files:?}");
        assert!(files.iter().all(|f| Path::new(f).is_absolute()));
        let elsewhere = pair("roomlerd.exe");
        let other = files_in(Path::new(r"D:\Roomler"));
        assert_eq!(look(&Fake::new(elsewhere), &other), Look::Nothing);
    }
}
