// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5131 — a copy of `roomlerd.exe` that a failed update left in the install folder
//! goes, once nothing can need it.
//!
//! A per-Machine update over a file another program holds puts the new release's file
//! beside it, as `TBM….tmp`, and leaves its rename for the boot. When that update then
//! fails, the rollback takes the rename back and leaves the file, 60 MB of it. Nothing
//! pending names it any more, so no boot, no later update and no uninstall removes it,
//! and a device whose updates keep failing gets one more each time. The service host is
//! there whether a later update works or not, so it removes it.
//!
//! A copy goes only where all of this holds:
//!
//! 1. it has Windows Installer's own name for one ([`pending_ops::is_copy_name`]) and
//!    is a plain file right in the machine's `Program Files\Roomler`. The way there is
//!    by handle and never through a link ([`HeldPath`]);
//! 2. both values of what waits for the boot could be read to their end, and neither
//!    has its name, as a source or as a destination;
//! 3. no install runs, and none is left suspended, which the next one would finish or
//!    take back first;
//! 4. all of this was so at the look before too, [`LOOK_AGAIN`] or longer ago, and for
//!    the same file, told by its number on the volume. So a copy that an install has
//!    just written is never taken. Its times say nothing: Windows Installer gives it
//!    those from the package;
//! 5. a per-Machine product is installed.
//!
//! 2, 3 and 5 are asked once more with the file open, right before the delete, and
//! what is deleted is the file that was opened. A delete that is refused is tried
//! again at a later look and said once.
//!
//! The look as the host stops ([`super::BootOps::look`]) has no part in it:
//! nothing here is lost by waiting for the next start, and Windows may be restarting.

use std::path::Path;
use std::time::{Duration, Instant};

use roomler_boot_ops::pending_ops;
use roomler_node_core::machine_tree::{FileId, HeldPath};
use roomler_node_core::no_wait::Deadline;

use super::{Here, LOOK_AGAIN, LOOK_EVERY, Machine};

/// Windows Installer's own record of the install that is under way, below the Windows
/// folder. It is there while one runs, and where msiexec was ended in the middle it
/// stays, with the mutex gone at once (measured on a hosted runner), until the next
/// install has dealt with it.
const IN_PROGRESS: &str = r"Installer\inprogressinstallinfo.ipi";

/// One of Windows Installer's copies in the install folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LeftCopy {
    name: String,
    id: FileId,
    len: u64,
}

/// What came of a delete.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Removed {
    Yes,
    /// It is not that file any more, or something needs it after all.
    No,
    Refused(String),
}

/// What the machine says about those copies, beside what [`Machine`] says.
pub(super) trait Folder: Machine {
    /// The plain files by such a name in the install folder; none where it cannot be
    /// read.
    fn copies(&self) -> Vec<LeftCopy>;
    fn install_suspended(&self) -> bool;
    /// Delete this one, if it is still that file and `still` says so with it open.
    fn remove(&self, copy: &LeftCopy, still: impl FnOnce() -> bool) -> Removed;
}

/// What keeps every copy where it is, whatever names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    Unreadable,
    InstallerRuns,
    Suspended,
    NotInstalled,
}

impl std::fmt::Display for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Kept::Unreadable => "what waits for the next restart of Windows cannot be read",
            Kept::InstallerRuns => "Windows Installer is running",
            Kept::Suspended => "an install was cut off, and the next one has to deal with it first",
            Kept::NotInstalled => "no per-Machine product is installed",
        })
    }
}

/// Which of `copies` nothing needs, or what keeps them all.
fn left(machine: &impl Folder, copies: &[LeftCopy]) -> Result<Vec<LeftCopy>, Kept> {
    let [first, second] = machine.pending().ok_or(Kept::Unreadable)?;
    let mut left = Vec::new();
    for copy in copies {
        let named = pending_ops::names_a_file([&first, &second], &copy.name);
        if !named.map_err(|_| Kept::Unreadable)? {
            left.push(copy.clone());
        }
    }
    if left.is_empty() {
        // Each one waits for the boot: there is no more to ask.
        Ok(left)
    } else if machine.installer_runs() {
        Err(Kept::InstallerRuns)
    } else if machine.install_suspended() {
        Err(Kept::Suspended)
    } else if !machine.product_installed() {
        Err(Kept::NotInstalled)
    } else {
        Ok(left)
    }
}

/// What the looks so far have seen.
#[derive(Default)]
pub(super) struct LeftCopies {
    /// The copies that nothing needed at the last look, each with the time of the
    /// first of the looks in a row that found it so.
    seen: Vec<(LeftCopy, Instant)>,
    /// The ones among them whose delete was refused, and that is said.
    refused: Vec<LeftCopy>,
    /// What kept them all at the last look, and that is said.
    kept: Option<Kept>,
}

impl LeftCopies {
    /// One look, and how long until the next. With no such file in the folder it
    /// is the listing of one folder.
    pub(super) fn look(&mut self, now: Instant, machine: &impl Folder) -> Duration {
        let copies = machine.copies();
        if copies.is_empty() {
            *self = Self::default();
            return LOOK_EVERY;
        }
        let left_now = match left(machine, &copies) {
            Ok(left_now) => left_now,
            Err(kept) => {
                if self.kept.replace(kept) != Some(kept) {
                    tracing::info!(
                        copies = copies.len(),
                        "copies that Windows Installer left in the install folder stay for now: {kept}"
                    );
                }
                self.seen.clear();
                return match kept {
                    Kept::InstallerRuns => LOOK_AGAIN,
                    Kept::Unreadable | Kept::Suspended | Kept::NotInstalled => LOOK_EVERY,
                };
            }
        };
        self.kept = None;
        self.refused.retain(|copy| left_now.contains(copy));
        let before = std::mem::take(&mut self.seen);
        let mut next = LOOK_EVERY;
        for copy in left_now {
            let since = before
                .iter()
                .find(|(seen, _)| *seen == copy)
                .map_or(now, |(_, since)| *since);
            if now.duration_since(since) < LOOK_AGAIN {
                self.seen.push((copy, since));
                next = LOOK_AGAIN;
                continue;
            }
            let one = std::slice::from_ref(&copy);
            match machine.remove(&copy, || left(machine, one).is_ok_and(|left| left == one)) {
                Removed::Yes => tracing::info!(
                    file = %copy.name,
                    bytes = copy.len,
                    "removed a copy of a file of ours that an install which failed left in the install folder"
                ),
                Removed::No => next = LOOK_AGAIN,
                Removed::Refused(why) => {
                    if !self.refused.contains(&copy) {
                        tracing::warn!(
                            bytes = copy.len,
                            "a copy that an install which failed left in the install folder could not be removed, and is tried again at every later look: {why}"
                        );
                        self.refused.push(copy.clone());
                    }
                    self.seen.push((copy, since));
                }
            }
        }
        next
    }
}

/// Our folder below `base`, reached by handle; `None` where it is not there.
/// One deadline for the way there and the caller's own open in it.
fn folder_below(base: &Path) -> Result<Option<HeldPath>, String> {
    HeldPath::base_until(base, Deadline::for_a_start())
        .and_then(|base| base.open_dir(crate::updater::INSTALL_FOLDER_NAME))
        .map_err(|why| why.to_string())
}

fn copies_below(base: &Path) -> Vec<LeftCopy> {
    let entries = folder_below(base).and_then(|folder| match folder {
        Some(folder) => folder.entries().map_err(|why| why.to_string()),
        None => Ok(Vec::new()),
    });
    let entries = entries.unwrap_or_else(|why| {
        tracing::debug!("the install folder was not looked at for copies: {why}");
        Vec::new()
    });
    entries
        .into_iter()
        .filter(|e| !e.is_dir && !e.is_link && pending_ops::is_copy_name(&e.name))
        .map(|e| LeftCopy {
            name: e.name,
            id: e.id,
            len: e.len,
        })
        .collect()
}

fn remove_below(base: &Path, copy: &LeftCopy, still: impl FnOnce() -> bool) -> Removed {
    let removed = folder_below(base).and_then(|folder| match folder {
        Some(folder) => folder
            .remove_file_if(&copy.name, copy.id, still)
            .map_err(|why| why.to_string()),
        None => Ok(false),
    });
    match removed {
        Ok(true) => Removed::Yes,
        Ok(false) => Removed::No,
        Err(why) => Removed::Refused(why),
    }
}

/// Whether an install may be suspended: only an [`IN_PROGRESS`] that is not there, for
/// certain, is no.
fn may_be_suspended(windows: &Path) -> bool {
    !pending_ops::is_gone(&windows.join(IN_PROGRESS).to_string_lossy())
}

impl Folder for Here {
    fn copies(&self) -> Vec<LeftCopy> {
        copies_below(&crate::appdirs::machine_program_files())
    }

    fn install_suspended(&self) -> bool {
        may_be_suspended(&crate::appdirs::windows_directory())
    }

    fn remove(&self, copy: &LeftCopy, still: impl FnOnce() -> bool) -> Removed {
        remove_below(&crate::appdirs::machine_program_files(), copy, still)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_node_core::machine_tree::test_support::{elevated_or_skip, junction};
    use std::cell::{Cell, RefCell};

    fn units(text: &str) -> Vec<u16> {
        text.replace('|', "\0").encode_utf16().collect()
    }

    /// Nothing waits for the boot.
    const NONE: &str = "||";
    /// Windows Installer's pair, by which the copy goes to the path at the boot.
    const RENAMED: &str = r"*1\??\C:\Program Files\Roomler\roomlerd.exe||*1\??\C:\Program Files\Roomler\TBM8FE9.tmp|*1\??\C:\Program Files\Roomler\roomlerd.exe||";
    /// What a later install that works makes of it (#5113).
    const DELETED: &str = r"*1\??\C:\Program Files\Roomler\TBM8FE9.tmp|||";
    /// A value that ends in the middle of an operation.
    const BROKEN: &str = r"\??\C:\Temp\a||\??\C:\Temp\b||";

    fn copy(id: u8) -> LeftCopy {
        LeftCopy {
            name: "TBM8FE9.tmp".to_string(),
            id: FileId([id; 16]),
            len: 60_303_872,
        }
    }

    /// What [`Fake`] says, and what may change between two of its answers.
    #[derive(Clone)]
    struct Says {
        pending: Option<[&'static str; 2]>,
        runs: bool,
        suspended: bool,
        product: bool,
    }

    /// Nothing needs a copy.
    const FREE: Says = Says {
        pending: Some([NONE, NONE]),
        runs: false,
        suspended: false,
        product: true,
    };

    struct Fake {
        copies: RefCell<Vec<LeftCopy>>,
        says: RefCell<Says>,
        /// What it says from the moment the file is open for its delete.
        at_the_delete: RefCell<Option<Says>>,
        refuses: Cell<bool>,
        asked: RefCell<Vec<&'static str>>,
        tries: Cell<u32>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                copies: RefCell::new(vec![copy(1)]),
                says: RefCell::new(FREE),
                at_the_delete: RefCell::default(),
                refuses: Cell::new(false),
                asked: RefCell::default(),
                tries: Cell::new(0),
            }
        }
        fn there(&self) -> bool {
            !self.copies.borrow().is_empty()
        }
    }

    impl Machine for Fake {
        fn pending(&self) -> Option<[Vec<u16>; 2]> {
            self.asked.borrow_mut().push("pending");
            self.says.borrow().pending.map(|values| values.map(units))
        }
        fn gone(&self, _copy: &str) -> bool {
            unreachable!("not a question of these looks")
        }
        fn installer_runs(&self) -> bool {
            self.asked.borrow_mut().push("installer");
            self.says.borrow().runs
        }
        fn product_installed(&self) -> bool {
            self.asked.borrow_mut().push("product");
            self.says.borrow().product
        }
        fn take_out(&self, _files: &[String]) {
            unreachable!("not theirs to do")
        }
    }

    impl Folder for Fake {
        fn copies(&self) -> Vec<LeftCopy> {
            self.copies.borrow().clone()
        }
        fn install_suspended(&self) -> bool {
            self.asked.borrow_mut().push("suspended");
            self.says.borrow().suspended
        }
        fn remove(&self, copy: &LeftCopy, still: impl FnOnce() -> bool) -> Removed {
            self.tries.set(self.tries.get() + 1);
            if self.refuses.get() {
                return Removed::Refused("it is open in another program".to_string());
            }
            if let Some(says) = self.at_the_delete.take() {
                self.says.replace(says);
            }
            if !still() {
                return Removed::No;
            }
            self.copies.borrow_mut().retain(|c| c != copy);
            Removed::Yes
        }
    }

    /// Condition 4: the first look only sees it, whatever the time, and it goes at
    /// one a minute on.
    #[test]
    fn a_copy_goes_at_a_second_look_a_minute_on_and_no_sooner() {
        let (start, fake, mut looks) = (Instant::now(), Fake::new(), LeftCopies::default());
        assert_eq!(looks.look(start, &fake), LOOK_AGAIN);
        assert!(fake.there());
        let sooner = start + LOOK_AGAIN - Duration::from_millis(1);
        assert_eq!(looks.look(sooner, &fake), LOOK_AGAIN);
        assert!(fake.there());
        assert_eq!(looks.look(start + LOOK_AGAIN, &fake), LOOK_EVERY);
        assert!(!fake.there());
        assert_eq!(fake.tries.get(), 1);
    }

    /// The host's clock follows this look too: with nothing else to come back for, the
    /// second look is a minute away and not an hour, and after it an hour is enough.
    #[test]
    fn a_copy_brings_the_hosts_next_look_a_minute_away() {
        let start = Instant::now();
        let mut ops = super::super::BootOps {
            files: Vec::new(),
            copies: LeftCopies::default(),
            next: start,
        };
        let machine = Fake::new();
        ops.tick_at(start, &machine);
        assert_eq!(ops.next, start + LOOK_AGAIN);
        ops.tick_at(start + LOOK_AGAIN, &machine);
        assert!(!machine.there());
        assert_eq!(ops.next, start + LOOK_AGAIN + LOOK_EVERY);
    }

    /// Condition 4: the same file, not the same name. An install that writes a new
    /// copy under it between the looks loses nothing.
    #[test]
    fn another_file_by_the_same_name_is_seen_anew() {
        let (start, fake, mut looks) = (Instant::now(), Fake::new(), LeftCopies::default());
        looks.look(start, &fake);
        fake.copies.replace(vec![copy(2)]);
        assert_eq!(looks.look(start + LOOK_AGAIN, &fake), LOOK_AGAIN);
        assert!(fake.there());
        looks.look(start + 2 * LOOK_AGAIN, &fake);
        assert!(!fake.there());
    }

    /// Conditions 2, 3 and 5, each at every one of the three times they are asked:
    /// at the look that first sees the copy, at the second, and once the file is open.
    #[test]
    fn a_copy_that_something_may_need_stays_at_either_look_and_up_to_its_delete() {
        let pending = |values| Says {
            pending: values,
            ..FREE
        };
        let cases = [
            (
                "a rename names it",
                pending(Some([RENAMED, NONE])),
                LOOK_EVERY,
            ),
            (
                "a delete, in the other value",
                pending(Some([NONE, DELETED])),
                LOOK_EVERY,
            ),
            ("a value cannot be read", pending(None), LOOK_EVERY),
            (
                "one ends in the middle",
                pending(Some([BROKEN, NONE])),
                LOOK_EVERY,
            ),
            ("and the other", pending(Some([NONE, BROKEN])), LOOK_EVERY),
            ("an install runs", Says { runs: true, ..FREE }, LOOK_AGAIN),
            (
                "one is suspended",
                Says {
                    suspended: true,
                    ..FREE
                },
                LOOK_EVERY,
            ),
            (
                "no product",
                Says {
                    product: false,
                    ..FREE
                },
                LOOK_EVERY,
            ),
        ];
        for (what, says, next) in cases {
            // At the first look: only the two after it count.
            let (start, fake, mut looks) = (Instant::now(), Fake::new(), LeftCopies::default());
            fake.says.replace(says.clone());
            assert_eq!(looks.look(start, &fake), next, "{what}");
            fake.says.replace(FREE);
            assert_eq!(looks.look(start + LOOK_EVERY, &fake), LOOK_AGAIN, "{what}");
            assert!(fake.there(), "{what}");

            // At the second, which also ends what the first saw.
            fake.says.replace(says.clone());
            looks.look(start + 2 * LOOK_EVERY, &fake);
            assert!(fake.there(), "{what}");
            fake.says.replace(FREE);
            looks.look(start + 3 * LOOK_EVERY, &fake);
            assert!(fake.there(), "{what}");
            assert_eq!(fake.tries.get(), 0, "{what}");

            // Between that look and the delete.
            fake.at_the_delete.replace(Some(says));
            assert_eq!(looks.look(start + 4 * LOOK_EVERY, &fake), LOOK_AGAIN);
            assert_eq!(fake.tries.get(), 1, "{what}");
            assert!(fake.there(), "{what}");

            // The control: with nothing in the way it goes.
            fake.says.replace(FREE);
            looks.look(start + 5 * LOOK_EVERY, &fake);
            looks.look(start + 6 * LOOK_EVERY, &fake);
            assert!(!fake.there(), "{what}");
        }
    }

    /// What costs nothing: no copy in the folder asks nobody anything, and copies
    /// that all wait for the boot ask only for what waits.
    #[test]
    fn a_look_asks_no_more_than_it_needs() {
        let (start, fake, mut looks) = (Instant::now(), Fake::new(), LeftCopies::default());
        fake.copies.borrow_mut().clear();
        assert_eq!(looks.look(start, &fake), LOOK_EVERY);
        assert!(fake.asked.borrow().is_empty());
        fake.copies.replace(vec![copy(1)]);
        fake.says.borrow_mut().pending = Some([RENAMED, NONE]);
        assert_eq!(looks.look(start, &fake), LOOK_EVERY);
        assert_eq!(*fake.asked.borrow(), ["pending"]);
    }

    /// A program that has it open costs a try an hour and one line. The next copy
    /// that is refused has a line of its own.
    #[test]
    fn a_refused_delete_is_tried_at_every_later_look_and_said_once() {
        let (start, fake, mut looks) = (Instant::now(), Fake::new(), LeftCopies::default());
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone()).finish();
        fake.refuses.set(true);
        roomler_log_capture::with_default(subscriber, || {
            looks.look(start, &fake);
            for hour in 1..=5 {
                assert_eq!(looks.look(start + hour * LOOK_EVERY, &fake), LOOK_EVERY);
            }
            assert_eq!(fake.tries.get(), 5);
            let said = |log: &roomler_log_capture::Captured| {
                log.text().matches("could not be removed").count()
            };
            assert_eq!(said(&log), 1, "{}", log.text());
            assert!(log.text().contains("open in another program"));
            fake.copies.replace(vec![copy(2)]);
            looks.look(start + 6 * LOOK_EVERY, &fake);
            looks.look(start + 7 * LOOK_EVERY, &fake);
            assert_eq!(said(&log), 2, "{}", log.text());
            fake.refuses.set(false);
            looks.look(start + 8 * LOOK_EVERY, &fake);
        });
        assert!(!fake.there());
    }

    /// Condition 1, in a folder of this test's own: only a plain file right in it, by
    /// Windows Installer's own name.
    #[test]
    fn only_a_plain_file_by_that_name_right_in_the_folder_is_a_copy() {
        let base = tempfile::tempdir().unwrap();
        let (ours, theirs) = (base.path().join("Roomler"), base.path().join("Other"));
        for folder in [&ours, &theirs, &ours.join("sub"), &ours.join("TBM2.tmp")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        junction(&ours.join("TBM3.tmp"), &theirs);
        for file in ["TBM1.tmp", "TBD9433.tmp", "TBM1.tmp.away", "roomlerd.exe"] {
            std::fs::write(ours.join(file), "ours").unwrap();
        }
        std::fs::write(ours.join("sub").join("TBM4.tmp"), "deeper").unwrap();
        std::fs::write(theirs.join("TBM5.tmp"), "beside").unwrap();

        let copies = copies_below(base.path());
        let names: Vec<_> = copies.iter().map(|c| (c.name.as_str(), c.len)).collect();
        assert_eq!(names, [("TBM1.tmp", 4)]);
        assert_eq!(remove_below(base.path(), &copies[0], || false), Removed::No);
        assert!(ours.join("TBM1.tmp").is_file());
        assert_eq!(remove_below(base.path(), &copies[0], || true), Removed::Yes);
        assert!(!ours.join("TBM1.tmp").exists());
        assert_eq!(remove_below(base.path(), &copies[0], || true), Removed::No);
        assert!(copies_below(base.path()).is_empty());
        for stays in ["TBM2.tmp", "TBM3.tmp", "TBD9433.tmp", "TBM1.tmp.away"] {
            assert!(ours.join(stays).symlink_metadata().is_ok(), "{stays}");
        }
        assert!(theirs.join("TBM5.tmp").is_file());
        assert!(copies_below(&base.path().join("nowhere")).is_empty());

        // The folder itself a link: it is not looked into.
        let linked = tempfile::tempdir().unwrap();
        junction(&linked.path().join("Roomler"), &theirs);
        assert!(copies_below(linked.path()).is_empty());
        let beside = copies_below(&{
            std::fs::rename(&ours, base.path().join("was")).unwrap();
            std::fs::rename(&theirs, &ours).unwrap();
            base.path().to_path_buf()
        });
        assert_eq!(beside.len(), 1, "the control: its file is a copy by itself");
    }

    /// Condition 1 — a link to a file, by such a name: a folder's listing gives it as a
    /// file, so only its being a link tells. Making one needs a right that an elevated
    /// account has, and CI's elevated lane.
    #[test]
    fn a_link_to_a_file_by_that_name_is_no_copy() {
        let base = tempfile::tempdir().unwrap();
        let ours = base.path().join("Roomler");
        std::fs::create_dir(&ours).unwrap();
        std::fs::write(base.path().join("theirs"), "theirs").unwrap();
        let link = ours.join("TBM8FE9.tmp");
        if let Err(e) = std::os::windows::fs::symlink_file(base.path().join("theirs"), &link) {
            assert!(!elevated_or_skip("a link by a copy's name"), "{e}");
            return;
        }
        assert!(copies_below(base.path()).is_empty());
        std::fs::write(ours.join("TBM1.tmp"), "ours").unwrap();
        assert_eq!(copies_below(base.path()).len(), 1, "the control");
    }

    /// A copy another program has open without sharing its deletion is refused, and
    /// goes once that lets go.
    #[test]
    fn a_held_copy_is_refused_until_it_is_let_go() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        let base = tempfile::tempdir().unwrap();
        let file = base.path().join("Roomler").join("TBM8FE9.tmp");
        std::fs::create_dir(base.path().join("Roomler")).unwrap();
        std::fs::write(&file, "held").unwrap();
        let copies = copies_below(base.path());
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&file)
            .unwrap();
        let refused = remove_below(base.path(), &copies[0], || true);
        let Removed::Refused(why) = refused else {
            panic!("{refused:?}");
        };
        assert!(why.contains("TBM8FE9.tmp"), "{why}");
        assert!(file.is_file());
        drop(held);
        assert_eq!(remove_below(base.path(), &copies[0], || true), Removed::Yes);
        assert!(!file.exists());
    }

    /// Condition 3's second half: the record of an install that was cut off, and an
    /// answer that is not known is "it may be".
    #[test]
    fn only_no_record_of_one_says_that_no_install_is_suspended() {
        let windows = tempfile::tempdir().unwrap();
        assert!(!may_be_suspended(windows.path()));
        std::fs::create_dir(windows.path().join("Installer")).unwrap();
        assert!(!may_be_suspended(windows.path()));
        let record = windows.path().join(IN_PROGRESS);
        std::fs::write(&record, "an install").unwrap();
        assert!(may_be_suspended(windows.path()));
        std::fs::remove_file(&record).unwrap();
        assert!(!may_be_suspended(windows.path()));
        // A path the system cannot answer for: not "not found".
        assert!(may_be_suspended(Path::new("C:\\no\0folder")));
    }
}
