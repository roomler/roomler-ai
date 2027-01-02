// SPDX-License-Identifier: MPL-2.0
//! The program that this host starts, its worker's and netd's, and the libraries
//! beside it, open in this process for as long as it runs.
//!
//! Our program never waits for another program that has a file open. So the host
//! opens what it starts, and what that loads from its own folder, itself before
//! the first start, and keeps it. Its opens share everything
//! ([`no_wait::keep_open`]): an update, a repair and an uninstall find the files
//! as they find one that a program runs from.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use roomler_node_core::no_wait::{self, Deadline, KeptOpen};

/// The program and its libraries ([the module](self)).
pub(super) struct OurProgram {
    folder: PathBuf,
    names: Vec<String>,
    kept: Option<KeptOpen>,
}

impl OurProgram {
    pub(super) fn of(exe: &Path) -> Self {
        let name = exe.file_name().map(|name| name.to_string_lossy());
        let libraries = crate::held_files::PROGRAM_FILES
            .into_iter()
            .filter(|name| name.ends_with(".dll"));
        Self {
            folder: exe.parent().unwrap_or(exe).to_path_buf(),
            names: name
                .iter()
                .map(|name| name.as_ref())
                .chain(libraries)
                .map(str::to_string)
                .collect(),
            kept: None,
        }
    }

    /// Open them again, right before a start: an update can have put others in
    /// their place since. Those of before stay open until these are.
    ///
    /// An error that [`no_wait::comes_from_held`]: another program has one of
    /// them past `until`. The start is not to be made then.
    pub(super) fn keep(&mut self, until: Deadline) -> Result<()> {
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        let kept = no_wait::keep_open(&self.folder, &names, until)
            .context("nothing was started from our folder")?;
        self.kept = Some(kept);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::held_files::{Hold, PROGRAM_FILES, hold};
    use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
    use std::time::Duration;

    /// A folder with the package's files, and the host's hold on what it starts.
    fn installed() -> (tempfile::TempDir, OurProgram) {
        let dir = tempfile::tempdir().expect("a folder");
        for name in PROGRAM_FILES {
            std::fs::write(dir.path().join(name), "one").expect("written");
        }
        let ours = OurProgram::of(&dir.path().join("roomlerd.exe"));
        (dir, ours)
    }

    fn some_time() -> Deadline {
        Deadline::after(Duration::from_secs(3))
    }

    /// The program itself and each library of the package, and no other program.
    #[test]
    fn the_program_and_its_libraries_are_nobodys_while_the_host_runs() {
        let (dir, mut ours) = installed();
        ours.keep(some_time()).expect("nobody has them");
        for name in PROGRAM_FILES {
            let taken = Holder::with(&dir.path().join(name), Kind::Batch, 0x80, 7).is_ok();
            let started_by_us = name == "roomlerd.exe" || name.ends_with(".dll");
            assert_eq!(taken, !started_by_us, "{name}");
        }
        drop(ours);
        for name in PROGRAM_FILES {
            drop(Holder::of(&dir.path().join(name), Kind::Batch));
        }
    }

    /// A library in use holds the start back, as the program does, and what was
    /// kept before stays so.
    #[test]
    fn a_library_in_use_holds_the_start_back() {
        let (dir, mut ours) = installed();
        ours.keep(some_time()).expect("nobody has them");
        // An update has put another in its place, and somebody has that one.
        let library = dir.path().join("msvcp140.dll");
        std::fs::rename(&library, dir.path().join("TBM1.tmp")).expect("moved aside");
        std::fs::write(&library, "two").expect("a new one");
        let theirs = Holder::of(&library, Kind::Batch);
        let (mut ours, held) = within(Duration::from_secs(8), move || {
            let held = ours.keep(Deadline::one_ask()).expect_err("in use");
            (ours, held)
        })
        .expect("it waits");
        assert!(no_wait::comes_from_held(&held), "{held:#}");
        assert!(format!("{held:#}").contains("msvcp140.dll"), "{held:#}");
        let program = dir.path().join("roomlerd.exe");
        assert!(Holder::with(&program, Kind::Batch, 0x80, 7).is_err());
        drop(theirs);
        ours.keep(some_time()).expect("let go of");
        assert!(Holder::with(&library, Kind::Batch, 0x80, 7).is_err());
    }

    /// Neither the step that stops the service nor the updater takes the host's
    /// hold for another program's.
    #[test]
    fn what_the_host_keeps_is_held_by_nobody() {
        let (dir, mut ours) = installed();
        ours.keep(some_time()).expect("nobody has them");
        for name in PROGRAM_FILES {
            assert_eq!(hold(&dir.path().join(name)), Hold::Free, "{name}");
        }
        let waited = crate::held_files::wait_for_ours(dir.path());
        assert_eq!(waited.words(), None);
    }

    /// Both arms that start the worker, and netd's, open the files first. The worker's look
    /// for a stop after that (#5196, `Orders::start`).
    #[test]
    fn every_start_of_our_program_opens_its_files_first() {
        let source = include_str!("../supervisor.rs");
        for (start, from) in [
            ("spawn_in_session_env(spawn_handle,", "SpawnDecision::"),
            ("  spawn_in_session(spawn_handle,", "SpawnDecision::"),
            (
                "winlogon_token::spawn_system_in_session(",
                "SpawnDecision::",
            ),
            (".arg(\"netd\")", "fn tick("),
        ] {
            let found: Vec<usize> = source.match_indices(start).map(|(at, _)| at).collect();
            assert!(!found.is_empty(), "{start:?} is in supervisor.rs");
            for at in found {
                let arm = &source[..at];
                let arm = &arm[arm.rfind(from).unwrap_or(0)..];
                let arm: String = arm.split_whitespace().collect();
                assert!(arm.contains("ours.keep(until)"), "{start:?}");
                let looks = arm.contains("orders.start(ours.keep(until),||");
                assert!(from == "fn tick(" || looks, "{start:?} looks for a stop");
            }
        }
    }
}
