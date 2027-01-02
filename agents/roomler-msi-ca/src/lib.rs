// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3375 — the per-Machine MSI's custom actions that carry the `Roomler`
//! service's `Environment` across a major upgrade.
//!
//! ## Why a DLL
//!
//! The MSI's `MajorUpgrade` is `afterInstallInitialize`
//! (`agents/roomlerd/wix-perMachine/main.wxs`), so the old product is removed
//! before the new files land. The `UnregisterService` of a product from before
//! #5110 deletes the service there: its registry key goes, and `Environment`
//! with it. (From one that has #5110 an upgrade keeps the service, and the carry
//! writes the same entries over themselves.) The
//! new `RegisterService` creates a fresh entry, and only the SystemContext
//! switch came back, written by the action after it. Every other entry
//! `roomlerd set-service-env-var` wrote lapsed at the next release, the
//! documented kill switch `ROOMLERD_SFTP_AS_USER=0` among them.
//!
//! The condition that deletes the service lives in the product being
//! removed, so nothing a new release changes there helps the update into it.
//! What does run before that removal is the new package's IMMEDIATE actions,
//! and only three kinds of them can hand a value on:
//!
//! - AppSearch cannot: for a `REG_MULTI_SZ` it "sets the property to a value
//!   beginning with a null" (the RegLocator table's docs), which reads empty;
//! - an EXE action cannot set a property at all, and before `InstallFiles` a
//!   `FileKey` one runs the OLD binary;
//! - a script action would put a script engine inside a SYSTEM msiexec on
//!   every corporate laptop's update.
//!
//! So a DLL, with two entry points for the carry:
//!
//! - [`msi::CaptureServiceEnvironment`]: immediate, before `InstallInitialize`
//!   on an upgrade. It reads the old service's `Environment` into the private
//!   property `RoomlerServiceEnvironment`.
//! - [`msi::RestoreServiceEnvironment`]: deferred, as LocalSystem, after
//!   `RegisterService` and before the SystemContext actions, which restart the
//!   service. It reads that value from `CustomActionData` and writes every
//!   carried entry back as it was, except the ones the installer owns
//!   ([`carry::INSTALLER_OWNED`]).
//!
//! Neither one ever fails an upgrade. Each logs what it did, by NAME, never a
//! value, and returns success, and the MSI schedules both with
//! `Return="ignore"`: an action that failed here would stop this device's
//! updates, and a systematic failure every device's. The values never reach a
//! command line, and the MSI hides both properties from its log.
//!
//! ## #5113 — a rollback puts SystemContext back as it was
//!
//! The rollback of `EnableSystemContext` always ran `disable-system-context`,
//! so an upgrade that failed took a SystemContext device out of the mode it ran
//! in. [`msi::CaptureSystemContext`]: immediate, before `InstallInitialize`,
//! wherever that rollback is scheduled. It reads the switch in the live
//! service's `Environment` as the service host does
//! ([`carry::system_context_on`]), and when it is on writes
//! `enable-system-context` into the property the rollback action takes its verb
//! from ([`carry::UNDO_PROPERTY`]). It fails nothing either: with no answer the
//! rollback disables, as before.
//!
//! ## #4196 — the files an install puts in place are there after the boot
//!
//! When something holds `roomlerd.exe` open without `FILE_SHARE_DELETE` while
//! the old product's removal deletes it, Windows Installer can neither delete
//! nor move it, so it schedules a delete at the next boot
//! (`PendingFileRenameOperations`) and the install ends 3010. The new product
//! then puts its file at the same path, or keeps the one there when it is of an
//! equal version, and neither cancels that delete: the session manager deleted
//! the NEW `roomlerd.exe` at the next boot, and the service could not start
//! (SCM 7000). Measured both ways in the #4196 lab, with a neutral process
//! holding the file. The per-user package has it too where its run has
//! administrator rights (#5494, below). Without them Windows Installer schedules
//! no boot-time delete in a folder the person can write ("unsafe path"): such a run
//! ends 0 and the file stays.
//!
//! What held the file does not matter, and the fix does not ask: the old
//! service's process, a worker it started in a session, the process of the old
//! product's own `UnregisterService` action, a scanner, a `roomler` call
//! running `roomlerd`. A running image can be renamed, so Windows Installer
//! moves it aside and nothing is left pending at its path; a handle that does
//! not share delete leaves the boot-time delete. The fix acts on that outcome,
//! with two entry points:
//!
//! - [`msi::ListInstalledFiles`]: immediate, after `InstallValidate`, on every
//!   run but an uninstall. It lists the full path of every file whose
//!   component stays installed ([`pending_ops::stays_local`]) and hands the
//!   list on as the next action's `CustomActionData`.
//! - [`msi::SpareInstalledFiles`]: deferred, as LocalSystem (in the per-user
//!   package as the person), after
//!   `InstallFiles`, so after the old product's removal and after whatever
//!   the new copy had to schedule. It takes every pending delete of a listed
//!   file out of both values ([`pending_ops::plan`]), unless a later operation
//!   puts a file at that path, which makes the delete the first half of a
//!   replacement. Every other operation stays, byte for byte.
//!
//! An uninstall keeps its deletes: they are what it wants. A rollback takes the
//! removal's delete back by itself, by the
//! `FileUndoRebootReplace` Windows Installer writes into the rollback script
//! beside it. Measured in #5113 with a hold that ended before the rollback, and
//! a new `roomlerd.exe` of an equal version and of a newer one. Under a hold that
//! outlasted the rollback a delete stayed, as the first half of a replacement:
//! the entry after it renames the old product's file onto the path. Both actions
//! are `Return="ignore"` and return success after a logged miss, like the carry's.
//!
//! ## #5113 — a replacement an EARLIER install left does not outlive this one
//!
//! That pair stays until the next boot, and so does the one of an upgrade that
//! worked under a hold (exit 3010). An upgrade that succeeds before that boot
//! would lose its own `roomlerd.exe` to the older one there: the spare keeps
//! the pair, because by its shape alone it is what an install wants for a
//! replacement of its own. The difference is whose it is, and that is read off
//! the time: `ListInstalledFiles` runs before anything of this install is
//! scheduled, so a rename onto one of its files that is pending THEN is older
//! ([`pending_ops::replacements_of`]). Where it finds one:
//!
//! - [`msi::DropOlderReplacements`]: commit, as LocalSystem, on a first install
//!   or an upgrade. It takes those renames out, then the deletes that nothing
//!   completes any more ([`pending_ops::drop_older`]), and leaves the older
//!   copies to be deleted at the boot. Windows Installer runs a commit action
//!   only once the install has succeeded, so a rollback finds the older pair as
//!   it was: it can be the file the installed product still waits for.
//! - [`msi::SpareInstalledFilesOnRollback`]: in a rollback, before the old
//!   product's removal is undone. That undo takes the first delete of the path
//!   back, the older pair's, and leaves this install's own as the last entry: no
//!   `roomlerd.exe` after the boot. Taking this install's own out is not enough:
//!   the older rename has then lost its delete, and does nothing. So it goes in
//!   front of the pair ([`pending_ops::plan_rollback`]), where the undo takes it
//!   and the pair stays as it was.
//!
//! Neither runs where rollback is turned off by policy (`DisableRollback`): there
//! the older pair stays, as before.
//!
//! ## #5128 — a new file that is held while the rollback deletes it
//!
//! That delete is the rollback's own, and nothing takes it back: Windows Installer
//! leaves it for the boot, and puts the old file at the same path milliseconds later.
//! The slot of `SpareInstalledFilesOnRollback` is between the two, so it is handed
//! every file the rollback puts back ([`pending_ops::rollback_files`]), not only those
//! with an older replacement, and takes such a delete out.
//!
//! ## #5133 — a replacement that has nothing left to do
//!
//! The run that finishes a held update puts the file in place, and what waited for
//! the boot is that same file. Its delete would cost the good one at a boot by which
//! something has removed the copy. [`msi::DropFinishedReplacements`]: commit, as
//! LocalSystem, after a run over the installed product. It asks the file at the path,
//! not how the run went ([`pending_ops::finished`]).
//!
//! What has to go on waiting is looked after by the service host, which takes the
//! delete out once the copy is gone ([`pending_ops::plan_copy_gone`],
//! `agents/roomlerd/src/win_service/boot_ops.rs`).
//!
//! ## #5196 — the service is stopped before Windows Installer looks
//!
//! With Restart Manager off for the package (#5122) Windows Installer looks for files
//! in use itself: in `InstallValidate` it goes through every module of every process,
//! once for the new product and once for the removal of the old one. On a PC with many
//! processes one look took 7.5 min. It looks only where one of the package's files, by
//! its path, is open, and in an update that was our own service.
//!
//! - [`msi::StopServiceFirst`]: immediate, right before `InstallValidate`, on an
//!   upgrade, a repair and a reinstall. Only the new package's immediate actions run
//!   before both looks. It is the service manager's Stop, the one the later step
//!   sends, and in here rather than in `roomlerd service stop`: a program that ran
//!   from the install folder would be in use itself, an older release may not know the
//!   verb, and only a DLL can hand on that the service has to come back.
//! - It stops the service only where that spares the look. A program of somebody
//!   else's that has a file of ours open, a plain handle included, brings the look
//!   back, and then the service would be down for all of it (209 s measured). So it
//!   asks first who has our files open, once more when the service is down, and starts
//!   it again at once where somebody came ([`stop_first`]).
//! - It picks its moment: it watches for 3 s first, and a program that opens a file of
//!   ours again and again leaves the service running. An older desktop app's own runs of
//!   `roomlerd` come every 10 s: the stop goes between two ([`stop_first::APP_ROUND`]).
//!   They are over before the next question, so they are read from the list of the
//!   processes, taken one after another.
//! - It waits for the program of ours that started `msiexec`: the updater starts the
//!   watcher of its install after that.
//! - [`msi::StartServiceAgain`]: immediate, as the install ends in an error or is
//!   cancelled. An immediate action has no rollback partner, and nothing else starts
//!   the service where a run ends before `InstallInitialize`.
//!
//! Every doubt leaves the service running for the step that has stopped it so far.
//!
//! ## #5216 — a restart is asked for only where a file waits for it
//!
//! Windows Installer notes that Windows has to restart as it leaves the old
//! `roomlerd.exe` to the next boot. The spare takes that delete out again, and the note
//! stays: a run with windows asked for a restart, and a silent one ended 3010, over a
//! file somebody had open for a moment.
//!
//! - `ListInstalledFiles` keeps what waits for the boot before the run schedules
//!   anything, as numbers and not as paths ([`restart::remember`]).
//! - `DropNeedlessRestart`: immediate, right after `InstallFinalize`, so after the last
//!   thing that can come. Where nothing came and no file of ours waits, it takes the note
//!   back (`MsiSetMode`). An entry it cannot place counts as one that waits, and with no
//!   list from before, or under `REBOOT=Force`, it leaves the note alone.
//!
//! ## #5367, #5355 — a per-user update meets no file in use
//!
//! In the per-User package alone, as the person who runs it, and never as the system.
//! Without administrator rights nothing can be left to the next start of Windows, and an
//! update that fails past the old version's removal leaves that person with no version
//! registered.
//!
//! - [`msi::LookFirst`]: immediate, before `InstallValidate`: whether another program
//!   holds a file that the copy replaces ([`look`]). [`msi::StopOverAHeldFile`] then ends
//!   the run, before anything is changed. It is the one entry point that can.
//! - [`msi::MoveFilesAside`], its rollback [`msi::PutFilesBackOnRollback`],
//!   [`msi::SettleFilesAside`] and [`msi::ClearFilesAside`]: our own files, which are in
//!   use as the daemon runs, have another name while the old version goes and the new
//!   files come ([`aside`]).
//!
//! #5631: a repair has the same steps. `msiexec /f` replaces every file with one of the
//! same version, so it met the running daemon's, and without administrator rights it
//! ended 1603.
//!
//! ## #5633 — Windows asks nobody to close Roomler for Roomler's own uninstall
//!
//! Also in the per-User package alone. Its uninstall from Windows' list of apps has basic
//! windows, and there Windows Installer had the person close the daemon that the uninstall
//! ends by itself. [`msi::HideFilesFromLook`] and [`msi::ShowFilesAfterLook`], both
//! immediate, stand right around `InstallValidate`: for that one look nothing is at our
//! files' paths ([`aside::hide`]), and nothing is stopped for it. Until the uninstall
//! itself begins the daemon runs on, so a person who answers from afar is still connected.
#![cfg_attr(
    test,
    allow(
        clippy::unchecked_time_subtraction,
        reason = "tests take times apart and back-date on purpose (#4640)"
    )
)]

pub mod aside;
pub mod carry;
pub mod look;
pub mod restart;
pub mod stop_first;
pub mod sweep;

#[cfg(windows)]
pub use roomler_boot_ops::boot_values;
pub use roomler_boot_ops::pending_ops;

#[cfg(windows)]
pub mod msi;
#[cfg(windows)]
pub mod service;
