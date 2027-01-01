// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5122 — another program has one of our files open while the per-Machine
//! product is updated.
//!
//! Restart Manager used to end such a program, and Windows Installer then
//! replaced the file. The package leaves other programs alone now, so an update
//! has to live with one. What matters is one right: a program that opened the
//! file without sharing its deletion keeps Windows Installer from moving it away.
//! The update then ends 3010, the new product is registered, the new
//! `roomlerd.exe` waits for the next boot, and the service runs the old one.
//!
//! Two things keep that from costing a device its updates, or its connection:
//!
//! - **Most holders let go within seconds** (a scan, an inventory). The step that
//!   stops the service waits for them, once it has stopped, for at most
//!   [`LET_GO_BOUND`] ([`wait_for_ours`]). Nothing held costs one look at seven
//!   files.
//! - **Where one did not**, the updater of the old file sees a newer release at
//!   every check, and used to install it again each time: a `msiexec /i` of a
//!   product that is there already, which replaces nothing and restarts the
//!   service. Now it sees that the installed product is that release
//!   ([`next`]). While the file is held it leaves it alone and says so in the last
//!   install's record. Once it is not, it runs the same MSI again with
//!   `REINSTALL=ALL`, which puts the older file right, with no restart of Windows.
//!   At most once in [`FINISH_AGAIN_AFTER`] for one release, so a device on which
//!   that does not help is not taken offline at every check.
//! - **A release that was pulled** while its update waits leaves the feed at an
//!   older one, which Windows Installer refuses to put over the newer product. That
//!   is left alone too.
//!
//! It does not read what is pending for the boot, because nothing hangs on it: a
//! file that can be replaced is replaced, and one that cannot has to wait whether
//! the boot has it or not. What the held update left there is the installed
//! product's own file: its install took out every older one as it succeeded
//! (#5113, `DropOlderReplacements`). Finishing is a maintenance run: once the file
//! at the path is that copy, the run takes out what waited (#5133,
//! `DropFinishedReplacements`). While it waits, the service host sees to it that the
//! copy is still there (`win_service/boot_ops.rs`).
//!
//! An update that FAILED is something else (#5125): there the installed product
//! is still the old one, so [`next`] says [`Next::Go`].
//!
//! **Who asks counts** (#5132). A check that a person asked for, a push or
//! `self-update`, starts nothing over a file that is held, says why, and says what
//! finishes it ([`waiting_here`], `UpdateWaitWord::WAITS_FOR_RESTART`). A process
//! without administrator rights cannot tell a held file from a free one
//! ([`Hold::Unknown`]): there a person's ask starts nothing either, and
//! `self-update` first asks the service, which can tell ([`crate::update_holds`]).

#[cfg(any(target_os = "windows", test))]
use crate::install_detect::{Flavour, InstalledProduct};
#[cfg(any(target_os = "windows", test))]
use chrono::{DateTime, Utc};
use roomler_ai_remote_control::models::HeldFile;
#[cfg(any(target_os = "windows", test))]
use std::cmp::Ordering;
use std::path::Path;
use std::time::Duration;
use tunnel_core::localapi::{UpdateHold, UpdateHoldsInfo};

/// The programs and libraries the per-Machine MSI puts in the install folder.
/// Not its text files: one of those held for the boot keeps nothing back.
pub const PROGRAM_FILES: [&str; 7] = [
    "roomlerd.exe",
    "roomler.exe",
    "roomlerdw.exe",
    "wintun.dll",
    "msvcp140.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
];

/// The libraries among them that Windows loads as `roomlerd.exe` starts: what
/// its import table names besides Windows' own (#4302).
pub const LOADED_AT_ITS_START: [&str; 3] =
    ["msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"];

/// How long the installer's stop waits for our files to be let go. The service is
/// down meanwhile, and the file can still go in later, so it covers a scan and no
/// more. With the stop before it (42 s) it stays far inside the 10 min after which
/// the watcher of an update ends `msiexec`.
pub const LET_GO_BOUND: Duration = Duration::from_secs(30);

/// The step between two looks.
const LET_GO_POLL: Duration = Duration::from_millis(200);

/// How long after one try to finish a held update the updater leaves the next.
pub const FINISH_AGAIN_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether another program keeps Windows from moving or deleting a file, as far as
/// this process can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Held,
    Free,
    /// This process has no right to ask: a person's, without administrator rights.
    /// The installer's steps and a SystemContext worker run as LocalSystem and can
    /// tell; the worker of an attended install is the signed-in person's and cannot.
    Unknown,
}

impl Hold {
    /// The word on the wire (`HeldFile::file`, `UpdateHold::file`).
    pub fn code(self) -> &'static str {
        match self {
            Self::Held => HeldFile::HELD,
            Self::Free => HeldFile::FREE,
            Self::Unknown => HeldFile::UNKNOWN,
        }
    }

    /// The word another process of ours said. One this build does not know says
    /// nothing about the file.
    pub fn from_code(word: &str) -> Self {
        [Self::Held, Self::Free]
            .into_iter()
            .find(|hold| hold.code() == word)
            .unwrap_or(Self::Unknown)
    }
}

/// What opening a file for deletion answered. No such file, and every other error,
/// is no hold that a wait could outlast.
#[cfg(any(target_os = "windows", test))]
fn hold_from(opened: Result<(), Option<i32>>) -> Hold {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match opened {
        Err(Some(ERROR_SHARING_VIOLATION)) => Hold::Held,
        Err(Some(ERROR_ACCESS_DENIED)) => Hold::Unknown,
        _ => Hold::Free,
    }
}

/// [`Hold`] of `path`: opening it for deletion, sharing everything ourselves, is
/// refused with a sharing violation where it is held. A program that RUNS from the
/// file does not refuse it, ours included: Windows Installer moves a running image
/// aside.
///
/// ⚠️ It never waits for another program (`FILE_COMPLETE_IF_OPLOCKED`, which only
/// `NtCreateFile` takes).
#[cfg(target_os = "windows")]
pub fn hold(path: &Path) -> Hold {
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, STATUS_OPLOCK_BREAK_IN_PROGRESS, STATUS_SUCCESS,
    };
    match open_to_delete(path) {
        Ok(STATUS_OPLOCK_BREAK_IN_PROGRESS) => Hold::Held,
        Ok(STATUS_SUCCESS) => hold_from(Ok(())),
        // SAFETY: a number in, a number out.
        Ok(status) => hold_from(Err(Some(unsafe { RtlNtStatusToDosError(status) } as i32))),
        Err(e) => hold_from(Err(e.raw_os_error())),
    }
}

/// What Windows answered to opening `path` with the rights `CreateFileW` asks for a
/// deletion, sharing everything, without a wait ([`hold`]). What it opened is closed
/// again.
#[cfg(target_os = "windows")]
fn open_to_delete(path: &Path) -> std::io::Result<windows_sys::Win32::Foundation::NTSTATUS> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_COMPLETE_IF_OPLOCKED, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
        FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{HANDLE, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    let mut name = nt_name(&std::path::absolute(path)?);
    let bytes = u16::try_from(name.len() * 2)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidFilename))?;
    let name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_mut_ptr(),
    };
    let what = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: std::ptr::null_mut(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut opened: HANDLE = std::ptr::null_mut();
    // SAFETY: a plain-data struct the call fills in; zeroes are valid.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `what` points at `name`, and `name` into the buffer: all outlive the call.
    let status = unsafe {
        NtCreateFile(
            &mut opened,
            DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            &what,
            &mut io,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_COMPLETE_IF_OPLOCKED,
            std::ptr::null(),
            0,
        )
    };
    if status >= 0 && !opened.is_null() {
        // SAFETY: a success, the oplock's answer too, leaves this process the handle.
        drop(unsafe { OwnedHandle::from_raw_handle(opened.cast()) });
    }
    Ok(status)
}

/// The full path `path` as `NtCreateFile` takes it.
#[cfg(target_os = "windows")]
fn nt_name(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = path.as_os_str().encode_wide().collect();
    let starts = |with: &str| {
        path.iter()
            .copied()
            .take(with.len())
            .eq(with.encode_utf16())
    };
    let (root, from) = if starts(r"\\?\") || starts(r"\\.\") {
        (r"\??\", 4)
    } else if starts(r"\\") {
        (r"\??\UNC\", 2)
    } else {
        (r"\??\", 0)
    };
    root.encode_utf16()
        .chain(path[from..].iter().copied())
        .collect()
}

/// Unix package managers replace a file whoever reads it.
#[cfg(not(target_os = "windows"))]
pub fn hold(_path: &Path) -> Hold {
    Hold::Free
}

/// Whether `path` is known to be held.
pub fn is_held(path: &Path) -> bool {
    hold(path) == Hold::Held
}

/// What a wait for our files came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    /// The files that were held at the first look.
    pub held: Vec<&'static str>,
    /// Those that still were at the end.
    pub left: Vec<&'static str>,
    pub took: Duration,
}

impl Waited {
    /// What the installer's log says of it; nothing where nothing was held.
    pub fn words(&self) -> Option<String> {
        if self.held.is_empty() {
            return None;
        }
        let secs = self.took.as_secs_f32();
        Some(if self.left.is_empty() {
            format!(
                "Another program had {} open; it let go after {secs:.1} s.",
                self.held.join(", ")
            )
        } else {
            format!(
                "Another program still has {} open after {secs:.1} s: what this run cannot \
                 replace waits for the next restart of Windows.",
                self.left.join(", ")
            )
        })
    }
}

/// Wait until `held` answers with no file, at most `bound`. `elapsed` is the time
/// since the wait began; `pause` sleeps.
fn wait_until_let_go(
    mut held: impl FnMut() -> Vec<&'static str>,
    bound: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> Waited {
    let first = held();
    let mut left = first.clone();
    loop {
        let took = elapsed();
        if left.is_empty() || took >= bound {
            return Waited {
                held: first,
                left,
                took,
            };
        }
        #[allow(
            clippy::unchecked_time_subtraction,
            reason = "took >= bound returned above"
        )]
        pause(LET_GO_POLL.min(bound - took));
        left = held();
    }
}

/// The installer's wait, once our own service has stopped, for whoever else has
/// our files in `dir` open.
pub fn wait_for_ours(dir: &Path) -> Waited {
    let began = std::time::Instant::now();
    let waited = wait_until_let_go(
        || {
            PROGRAM_FILES
                .into_iter()
                .filter(|name| is_held(&dir.join(name)))
                .collect()
        },
        LET_GO_BOUND,
        || began.elapsed(),
        std::thread::sleep,
    );
    tracing::info!(held = ?waited.held, left = ?waited.left, took_ms = waited.took.as_millis() as u64, "our files are let go, or the wait is over");
    waited
}

/// Who an update check is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asker {
    /// Nobody: the timer, and the recheck after an outage. Where this process cannot
    /// tell whether the file is held, it tries, and [`FINISH_AGAIN_AFTER`] alone
    /// keeps its tries apart.
    Timer,
    /// A person who named no release: a push, `self-update`. `told` is what the service
    /// said it leaves alone, where this process cannot tell itself
    /// ([`crate::update_holds::ask_the_service`]).
    Person { told: Option<UpdateHoldsInfo> },
    /// A push that names this very release. It does not mind the time between two
    /// tries, which is for the checks nobody named a release for.
    ByName,
}

impl Asker {
    /// A push that names no release, in the process that would install it.
    pub const PUSH: Self = Self::Person { told: None };

    fn told(&self) -> &[UpdateHold] {
        match self {
            Self::Person { told: Some(told) } => &told.holds,
            _ => &[],
        }
    }

    /// What `own`, this process's look at the file, comes to for this asker, with the
    /// service's own sentence where that is what counts.
    #[cfg(any(target_os = "windows", test))]
    fn sees(&self, own: Hold) -> (Hold, Option<&str>) {
        let waits = |hold: &&UpdateHold| hold.state == UpdateHold::WAITS_FOR_RESTART;
        match self.told().iter().find(waits) {
            Some(hold) if own == Hold::Unknown => (
                Hold::from_code(&hold.file),
                Some(hold.why.as_str()).filter(|why| !why.is_empty()),
            ),
            _ => (own, None),
        }
    }

    /// Why the service leaves `release` alone, where it said that it holds it back
    /// (#5125): its record is not this process's to read.
    pub fn held_back(&self, release: &str) -> Option<&str> {
        let release = crate::updater::bare_version(release);
        self.told()
            .iter()
            .find(|hold| hold.state == UpdateHold::HELD_BACK && hold.version == release)
            .map(|hold| hold.why.as_str())
    }
}

/// What an update check does about the newer release it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The installed product is not that release yet: install it.
    Go,
    /// It is, and only our file is older: run the same MSI again, with
    /// `REINSTALL=ALL`.
    Finish,
    /// It is, or a newer one is, and there is nothing to do about it now. `about` is
    /// the installed release, whose install the record is of.
    Leave { about: String, why: String },
}

/// The newest installed per-Machine product: how its version compares with release
/// `latest`, and that version.
#[cfg(any(target_os = "windows", test))]
fn installed<'a>(latest: &str, products: &'a [InstalledProduct]) -> Option<(Ordering, &'a str)> {
    use crate::version_sweep::{own_msi_version, parse_msi_version};
    products
        .iter()
        .filter(|product| product.flavour == Flavour::PerMachine)
        .filter_map(|product| product.version.as_deref())
        .max_by_key(|version| parse_msi_version(version))
        .map(|version| {
            let wanted = own_msi_version(&crate::updater::bare_version(latest));
            (parse_msi_version(version).cmp(&wanted), version)
        })
}

/// [`Next`] for the release `latest` on a device whose `roomlerd.exe` is still `current`.
/// `itself`: the device looks for updates by itself ([`crate::updater::updates_itself`]).
#[cfg(any(target_os = "windows", test))]
fn next(
    latest: &str,
    current: &str,
    products: &[InstalledProduct],
    asker: &Asker,
    itself: bool,
    hold: impl FnOnce() -> Hold,
    tried_lately: impl FnOnce() -> bool,
) -> Next {
    let latest = crate::updater::bare_version(latest);
    match installed(&latest, products) {
        Some((Ordering::Equal, _)) => {}
        Some((Ordering::Greater, newer)) => {
            return Next::Leave {
                about: newer.to_string(),
                why: format!(
                    "{newer} is installed, but roomlerd.exe is still {current}, and {latest}, the \
                     release to install, cannot go in over a newer one. The new file goes in at \
                     the next restart of Windows (Restart, not Shut down), or with a release \
                     after {newer}"
                ),
            };
        }
        _ => return Next::Go,
    }
    let (hold, told) = asker.sees(hold());
    let says = || {
        told.map_or_else(
            || still(&latest, current, hold, itself),
            |why| why.trim_end_matches('.').to_string(),
        )
    };
    let why = match hold {
        Hold::Held => says(),
        Hold::Unknown if *asker != Asker::Timer => says(),
        _ if *asker != Asker::ByName && tried_lately() => {
            let tried = format!(
                "{latest} is installed, but roomlerd.exe is still {current}, also after a try \
                 within the last day to put the new one in"
            );
            if itself {
                format!(
                    "{tried}. The next try comes a day after that one; a restart of Windows may \
                     finish it before"
                )
            } else {
                format!("{tried}. A restart of Windows may finish it")
            }
        }
        _ => return Next::Finish,
    };
    Next::Leave { about: latest, why }
}

/// The sentence for a device whose installed product is `installed` while its
/// `roomlerd.exe` is still `running`: why, and what puts the new one in. Where the device
/// does not look for updates by itself (`itself`), that is the restart alone.
fn still(installed: &str, running: &str, hold: Hold, itself: bool) -> String {
    let (why, check) = match hold {
        Hold::Held => (
            "another program has the file open",
            "at the first check after that program lets go, or ",
        ),
        // A check tries it once in [`FINISH_AGAIN_AFTER`].
        Hold::Free => (
            "another program had the file open when the update ran",
            "at an update check within a day, or ",
        ),
        Hold::Unknown => ("the file was in use when the update ran", ""),
    };
    let check = if itself { check } else { "" };
    format!(
        "{installed} is installed, but roomlerd.exe is still {running}: {why}. The new one goes \
         in {check}at the next restart of Windows (Restart, not Shut down)"
    )
}

/// #5132 — a release that is installed here while the `roomlerd.exe` that runs is
/// still an older one, whoever installed it and whether or not anybody asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// The installed release, as a plain version.
    pub installed: String,
    pub hold: Hold,
}

impl Waiting {
    /// The sentence for a person at this device. `itself`: it looks for updates by itself.
    pub fn sentence(&self, running: &str, itself: bool) -> String {
        still(&self.installed, running, self.hold, itself)
    }

    /// The word the caps carry: versions and words only.
    pub fn word(&self) -> HeldFile {
        HeldFile {
            version: self.installed.clone(),
            file: self.hold.code().into(),
        }
    }
}

/// [`Waiting`] among `products` for a device that runs `current`.
#[cfg(any(target_os = "windows", test))]
fn waiting(
    current: &str,
    products: &[InstalledProduct],
    hold: impl FnOnce() -> Hold,
) -> Option<Waiting> {
    let (Ordering::Greater, newer) = installed(current, products)? else {
        return None;
    };
    Some(Waiting {
        installed: newer.to_string(),
        hold: hold(),
    })
}

/// [`Waiting`] on this device. Cheap where nothing waits: a few registry reads. The
/// file is asked about only where one does.
#[cfg(target_os = "windows")]
pub fn waiting_here() -> Option<Waiting> {
    use crate::updater::WindowsInstallFlavour;
    #[cfg(test)]
    if let Some(device) = DeviceForTest::here() {
        return device.waiting();
    }
    if crate::updater::current_install_flavour() != WindowsInstallFlavour::PerMachine {
        return None;
    }
    waiting(
        env!("CARGO_PKG_VERSION"),
        &crate::install_detect::enumerate_installed_products(),
        own_hold,
    )
}

/// Off Windows no installer leaves a file for the boot.
#[cfg(not(target_os = "windows"))]
pub fn waiting_here() -> Option<Waiting> {
    #[cfg(test)]
    if let Some(device) = DeviceForTest::here() {
        return device.waiting();
    }
    None
}

/// The hold on the `roomlerd.exe` this process runs from.
#[cfg(target_os = "windows")]
fn own_hold() -> Hold {
    std::env::current_exe().map_or(Hold::Free, |exe| hold(&exe))
}

/// The marker of the last try to finish a held update, beside `update-attempt`.
#[cfg(target_os = "windows")]
fn finish_marker() -> Option<std::path::PathBuf> {
    crate::logging::log_dir().map(|dir| dir.join("finish-attempt"))
}

/// Mark a try to finish `release` in `marker`: whether it is on disk.
#[cfg(any(target_os = "windows", test))]
fn mark_try(marker: &Path, release: &str, now: DateTime<Utc>) -> bool {
    let release = crate::updater::bare_version(release);
    crate::updater::write_attempt_marker(marker, &format!("{release} {}\n", now.to_rfc3339()))
}

/// Take that back: the installer never had its turn.
#[cfg(any(target_os = "windows", test))]
fn unmark_try(marker: &Path) {
    crate::updater::write_attempt_marker(marker, "");
}

/// Whether `marker` tells of a try to finish `release` within
/// [`FINISH_AGAIN_AFTER`]. A time ahead of `now` was written by a clock that has been
/// set back since, and says nothing about how long ago that was: no try.
#[cfg(any(target_os = "windows", test))]
fn tried_lately(marker: &Path, release: &str, now: DateTime<Utc>) -> bool {
    let Ok(text) = crate::logging::read_text(marker) else {
        return false;
    };
    let Some((tried, at)) = text.trim().split_once(' ') else {
        return false;
    };
    let ago = DateTime::parse_from_rfc3339(at)
        .ok()
        .and_then(|at| now.signed_duration_since(at).to_std().ok());
    tried == crate::updater::bare_version(release)
        && ago.is_some_and(|ago| ago < FINISH_AGAIN_AFTER)
}

/// What `msiexec` ends with, having done nothing, while another install runs
/// (`ERROR_INSTALL_ALREADY_RUNNING`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const ANOTHER_INSTALL_RUNS: i32 = 1618;

/// The try [`finishes`] marked never began: the prompt was declined, or
/// [`ANOTHER_INSTALL_RUNS`]. The next check may try again.
#[cfg(target_os = "windows")]
pub(crate) fn never_began() {
    if let Some(marker) = finish_marker() {
        unmark_try(&marker);
    }
}

/// #5125 — whether the installed product is `running`: the program that runs can be a
/// new one whose install is being taken back.
#[cfg(target_os = "windows")]
pub(crate) fn is_installed(running: &str, per_machine: bool) -> bool {
    use crate::version_sweep::{own_msi_version, parse_msi_version};
    let flavour = if per_machine {
        Flavour::PerMachine
    } else {
        Flavour::PerUser
    };
    let own = own_msi_version(running);
    crate::install_detect::enumerate_installed_products()
        .iter()
        .filter(|product| product.flavour == flavour)
        .any(|product| product.version.as_deref().map(parse_msi_version) == Some(own))
}

/// [`next`] on this device, for the updater's check. A per-user install is left to
/// what it did before: its MSI is another (docs/installation.md).
#[cfg(target_os = "windows")]
pub(crate) fn next_here(latest: &str, asker: &Asker) -> Next {
    use crate::updater::WindowsInstallFlavour;
    #[cfg(test)]
    if let Some(next) = next_for_test(latest, asker) {
        return next;
    }
    if crate::updater::current_install_flavour() != WindowsInstallFlavour::PerMachine {
        return Next::Go;
    }
    next(
        latest,
        env!("CARGO_PKG_VERSION"),
        &crate::install_detect::enumerate_installed_products(),
        asker,
        crate::updater::updates_itself(),
        own_hold,
        || finish_marker().is_some_and(|m| tried_lately(&m, latest, Utc::now())),
    )
}

/// Off Windows no installer leaves a file for the boot.
#[cfg(not(target_os = "windows"))]
pub(crate) fn next_here(_latest: &str, _asker: &Asker) -> Next {
    #[cfg(test)]
    if let Some(next) = next_for_test(_latest, _asker) {
        return next;
    }
    Next::Go
}

/// A device for the updater's tests: its installed product and the hold on its file.
/// It runs this build.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct DeviceForTest {
    pub installed: String,
    pub hold: Hold,
}

#[cfg(test)]
thread_local! {
    static DEVICE_HERE: std::cell::RefCell<Option<DeviceForTest>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
impl DeviceForTest {
    pub(crate) fn here() -> Option<Self> {
        DEVICE_HERE.with(|d| d.borrow().clone())
    }

    /// This thread is on that device from now on, or on none.
    pub(crate) fn set(device: Option<Self>) {
        DEVICE_HERE.with(|d| *d.borrow_mut() = device);
    }

    fn products(&self) -> [InstalledProduct; 1] {
        [InstalledProduct {
            flavour: Flavour::PerMachine,
            product_code: String::new(),
            version: Some(self.installed.clone()),
        }]
    }

    fn waiting(&self) -> Option<Waiting> {
        waiting(env!("CARGO_PKG_VERSION"), &self.products(), || self.hold)
    }
}

#[cfg(test)]
fn next_for_test(latest: &str, asker: &Asker) -> Option<Next> {
    let device = DeviceForTest::here()?;
    Some(next(
        latest,
        env!("CARGO_PKG_VERSION"),
        &device.products(),
        asker,
        true,
        || device.hold,
        || false,
    ))
}

/// The property that makes `msiexec /i` of an installed product put its older
/// files right. With none it replaces nothing. The default `REINSTALLMODE`
/// (`omus`) copies a file that is missing or older, so one that is right already
/// is not touched, whoever has it open.
#[cfg(any(target_os = "windows", test))]
pub(crate) const FINISH_PROPERTY: (&str, &str) = ("REINSTALL", "ALL");

/// Whether an installer of release `latest` that is about to run finds its product
/// installed, and so needs [`FINISH_PROPERTY`]. The try is marked on disk first,
/// and one that cannot be marked does not run: without the mark the next check
/// would try again, and the one after it.
#[cfg(target_os = "windows")]
pub(crate) fn finishes(latest: &str) -> anyhow::Result<bool> {
    let products = crate::install_detect::enumerate_installed_products();
    if !matches!(installed(latest, &products), Some((Ordering::Equal, _))) {
        return Ok(false);
    }
    let marked = finish_marker().is_some_and(|m| mark_try(&m, latest, Utc::now()));
    anyhow::ensure!(
        marked,
        "{latest} is installed already, and the try to put its files in could not be recorded"
    );
    tracing::info!(
        latest,
        "the installed product is this release already: its older files are replaced"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn product(flavour: Flavour, version: &str) -> InstalledProduct {
        InstalledProduct {
            flavour,
            product_code: "{00000000-0000-0000-0000-000000000000}".to_string(),
            version: Some(version.to_string()),
        }
    }

    fn asked(latest: &str, products: &[InstalledProduct], held: bool, lately: bool) -> Next {
        let hold = if held { Hold::Held } else { Hold::Free };
        asks(latest, products, &Asker::Timer, hold, lately)
    }

    fn asks(
        latest: &str,
        products: &[InstalledProduct],
        asker: &Asker,
        hold: Hold,
        lately: bool,
    ) -> Next {
        next(latest, "0.4.254", products, asker, true, || hold, || lately)
    }

    /// The update that ended 3010: the product is the release the feed names, and
    /// this file is the one before it. Up to #5122 each check installed it again.
    #[test]
    fn an_installed_release_is_not_installed_again_over_a_held_file() {
        let there = [product(Flavour::PerMachine, "0.4.255")];
        let Next::Leave { about, why } = asked("agent-v0.4.255", &there, true, false) else {
            panic!("repeated over a held file");
        };
        assert_eq!(about, "0.4.255");
        assert!(why.contains("another program has the file open"), "{why}");
        assert!(why.contains("still 0.4.254"), "{why}");
        // Held, and tried a while ago: it still says what it waits for.
        assert_eq!(
            asked("agent-v0.4.255", &there, true, true),
            Next::Leave { about, why }
        );
    }

    /// A release that was pulled while its update waits: the feed names the one before
    /// it, which Windows Installer refuses to put over the newer product. Nothing is
    /// tried, and the record of the installed release says why.
    #[test]
    fn a_product_newer_than_the_feed_is_left_alone() {
        let there = [
            product(Flavour::PerMachine, "0.4.256"),
            product(Flavour::PerMachine, "0.4.255"),
        ];
        for products in [&there[..1], &there[..]] {
            for asker in &[Asker::Timer, Asker::PUSH, Asker::ByName] {
                let hold = || panic!("not asked: no try could go in");
                let lately = || panic!("not asked: no try could go in");
                let to = "agent-v0.4.255";
                let next = next(to, "0.4.254", products, asker, true, hold, lately);
                let Next::Leave { about, why } = next else {
                    panic!("an install that the newer product refuses: {next:?}");
                };
                assert_eq!(about, "0.4.256");
                assert!(why.contains("0.4.256 is installed"), "{why}");
                assert!(why.contains("still 0.4.254"), "{why}");
                assert!(why.contains("0.4.255"), "{why}");
            }
        }
        // The next release goes in over it.
        assert_eq!(asked("agent-v0.4.257", &there, true, true), Next::Go);
    }

    #[test]
    fn it_is_finished_once_the_file_is_let_go_and_at_most_once_a_day() {
        let there = [product(Flavour::PerMachine, "0.4.255")];
        assert_eq!(asked("agent-v0.4.255", &there, false, false), Next::Finish);
        let Next::Leave { why, .. } = asked("agent-v0.4.255", &there, false, true) else {
            panic!("tried again within the day");
        };
        assert!(why.contains("within the last day"), "{why}");
        assert!(FINISH_AGAIN_AFTER >= Duration::from_secs(24 * 3600));
    }

    /// #5132 — who asks counts. Nobody's install runs over a file that is held; a
    /// person's ask starts none either where this process cannot tell; and a push that
    /// names the release does not wait for the day after a try.
    #[test]
    fn a_persons_ask_starts_nothing_over_a_file_that_may_be_held() {
        let there = [product(Flavour::PerMachine, "0.4.255")];
        let told = |file: Hold| Asker::Person {
            told: Some(UpdateHoldsInfo {
                running: "0.4.254".into(),
                holds: vec![UpdateHold {
                    version: "0.4.255".into(),
                    state: UpdateHold::WAITS_FOR_RESTART.into(),
                    file: file.code().into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        let leaves =
            |asker: &Asker, hold, lately| match asks("agent-v0.4.255", &there, asker, hold, lately)
            {
                Next::Leave { about, why } => {
                    assert_eq!(about, "0.4.255");
                    assert!(why.contains("0.4.255 is installed"), "{why}");
                    assert!(why.contains("restart of Windows"), "{why}");
                    Some(why)
                }
                Next::Finish => None,
                Next::Go => panic!("it is installed"),
            };
        use Hold::{Free, Held, Unknown};
        for (asker, hold, lately, says) in [
            (Asker::Timer, Held, false, Some("another program has")),
            (Asker::PUSH, Held, false, Some("another program has")),
            (Asker::ByName, Held, true, Some("another program has")),
            (Asker::Timer, Free, false, None),
            (Asker::PUSH, Free, false, None),
            (Asker::ByName, Free, false, None),
            (Asker::Timer, Free, true, Some("within the last day")),
            (Asker::PUSH, Free, true, Some("within the last day")),
            (Asker::ByName, Free, true, None),
            // The worker of an attended install: the timer tries once a day.
            (Asker::Timer, Unknown, false, None),
            (Asker::Timer, Unknown, true, Some("within the last day")),
            (Asker::PUSH, Unknown, false, Some("was in use")),
            (Asker::ByName, Unknown, false, Some("was in use")),
            // `self-update` of a person, with what the service said.
            (told(Held), Unknown, false, Some("another program has")),
            (told(Free), Unknown, false, None),
            (told(Free), Unknown, true, Some("within the last day")),
            // Its own look counts where it can tell.
            (told(Free), Held, false, Some("another program has")),
            (told(Held), Free, false, None),
        ] {
            let why = leaves(&asker, hold, lately);
            assert!(
                match (&why, says) {
                    (Some(why), Some(says)) => why.contains(says),
                    (None, None) => true,
                    _ => false,
                },
                "{asker:?}, {hold:?}, tried lately {lately}: {why:?}"
            );
        }
        // The service's own sentence is the one that counts then: it knows whether the
        // device looks for updates by itself. This process's own look needs none.
        let mut says = told(Held);
        if let Asker::Person { told: Some(told) } = &mut says {
            told.holds[0].why = "0.4.255 is installed; a restart of Windows finishes it.".into();
        }
        let leave = |hold| match asks("agent-v0.4.255", &there, &says, hold, false) {
            Next::Leave { why, .. } => why,
            next => panic!("{next:?}"),
        };
        assert_eq!(
            leave(Unknown),
            "0.4.255 is installed; a restart of Windows finishes it"
        );
        assert!(leave(Held).contains("another program has"));
        // Nobody's next try is promised where nobody looks by itself.
        let tried = |itself| {
            let to = "agent-v0.4.255";
            let asker = Asker::PUSH;
            match next(to, "0.4.254", &there, &asker, itself, || Free, || true) {
                Next::Leave { why, .. } => why,
                next => panic!("{next:?}"),
            }
        };
        assert!(tried(true).contains("next try comes a day after"));
        assert!(tried(false).ends_with("A restart of Windows may finish it"));
        // A service that holds a release back says nothing about the file.
        let back = Asker::Person {
            told: Some(UpdateHoldsInfo {
                running: "0.4.254".into(),
                holds: vec![UpdateHold {
                    version: "0.4.256".into(),
                    state: UpdateHold::HELD_BACK.into(),
                    why: "0.4.256 is held back".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        assert!(leaves(&back, Unknown, false).is_some());
        assert_eq!(
            back.held_back("agent-v0.4.256"),
            Some("0.4.256 is held back")
        );
        assert_eq!(back.held_back("0.4.255"), None);
    }

    /// #5132 — the state the devices page and the desktop app show: a newer product is
    /// installed than the file that runs, whoever put it there.
    #[test]
    fn a_device_that_runs_an_older_file_than_is_installed_waits() {
        let there = [
            product(Flavour::PerMachine, "0.4.255"),
            product(Flavour::PerUser, "0.4.299"),
        ];
        let found = waiting("0.4.254", &there, || Hold::Held).expect("it waits");
        assert_eq!(
            serde_json::to_value(found.word()).unwrap(),
            serde_json::json!({ "version": "0.4.255", "file": "held" })
        );
        for (hold, says) in [
            (Hold::Held, "another program has the file open"),
            (Hold::Free, "at an update check within a day"),
            (Hold::Unknown, "in use when the update ran"),
        ] {
            let said = Waiting {
                hold,
                ..found.clone()
            }
            .sentence("0.4.254", true);
            assert!(said.starts_with("0.4.255 is installed, but"), "{said}");
            assert!(
                said.contains("still 0.4.254") && said.contains(says),
                "{said}"
            );
            assert!(said.ends_with("(Restart, not Shut down)"), "{said}");
            assert_eq!(Hold::from_code(hold.code()), hold);
        }
        // A device that does not look for updates by itself is promised no check.
        for hold in [Hold::Held, Hold::Free, Hold::Unknown] {
            let waiting = Waiting {
                hold,
                ..found.clone()
            };
            let said = waiting.sentence("0.4.254", false);
            assert!(said.starts_with("0.4.255 is installed, but"), "{said}");
            assert!(!said.contains("check"), "{said}");
            let restart = "goes in at the next restart of Windows (Restart, not Shut down)";
            assert!(said.ends_with(restart), "{said}");
        }
        assert_eq!(Hold::from_code("a later word"), Hold::Unknown);
        // The common device is asked nothing about its file.
        let never = || panic!("nothing waits");
        assert_eq!(waiting("0.4.255", &there, never), None);
        assert_eq!(waiting("0.4.256", &there, never), None);
        assert_eq!(waiting("0.4.254", &there[1..], never), None);
        assert_eq!(waiting("0.4.254", &[], never), None);
    }

    /// No right to ask is not "free" (#5132): a person's process gets that answer for
    /// every file of a per-Machine install.
    #[test]
    fn a_refused_look_is_not_a_free_file() {
        assert_eq!(hold_from(Ok(())), Hold::Free);
        assert_eq!(hold_from(Err(Some(32))), Hold::Held);
        assert_eq!(hold_from(Err(Some(5))), Hold::Unknown);
        // No such file, and an error with no code.
        assert_eq!(hold_from(Err(Some(2))), Hold::Free);
        assert_eq!(hold_from(Err(None)), Hold::Free);
    }

    /// A marker that another program has open tells of no try, as one that does
    /// not read, and is not waited for: a try begins only where it can be marked.
    #[cfg(windows)]
    #[test]
    fn a_marker_in_use_is_not_waited_for() {
        use roomler_node_core::no_wait::test_support::{Holder, Kind, done_beside};
        for kind in Kind::STOP_A_READ {
            let dir = tempfile::tempdir().expect("a folder");
            let marker = dir.path().join("finish-attempt");
            let now = Utc::now();
            assert!(mark_try(&marker, "agent-v0.4.255", now));
            let holder = Holder::of(&marker, kind);
            let later = std::time::Duration::from_secs(3);
            let said = done_beside(Some(&holder), later, move || {
                tried_lately(&marker, "agent-v0.4.255", now)
            });
            assert_eq!(said, Some(false), "{kind:?}");
        }
    }

    /// The day counts for one release, by a clock that was right, and only where
    /// Windows Installer had its turn.
    #[test]
    fn a_try_counts_for_its_own_release_and_not_from_the_future() {
        let dir = tempfile::tempdir().expect("a folder");
        let marker = dir.path().join("finish-attempt");
        let at =
            |hours: i64| DateTime::from_timestamp(1_800_000_000 + hours * 3600, 0).expect("a time");
        let lately = |release: &str, hours: i64| tried_lately(&marker, release, at(hours));
        assert!(!lately("agent-v0.4.255", 0), "no marker");
        assert!(mark_try(&marker, "agent-v0.4.255", at(0)));
        assert!(lately("agent-v0.4.255", 0) && lately("0.4.255", 23));
        assert!(!lately("agent-v0.4.255", 24));
        // The release after it was held too, a few hours later.
        assert!(!lately("agent-v0.4.256", 5));
        // Marked while the clock was ahead, by an hour or by years.
        assert!(!lately("agent-v0.4.255", -1));
        assert!(!lately("agent-v0.4.255", -30_000));
        // The prompt was declined, or another install was running.
        unmark_try(&marker);
        assert!(!lately("agent-v0.4.255", 1), "a try that never began");
        // What is no marker of this updater's tells of no try.
        for text in [
            "",
            "0.4.255",
            "2026-12-23T08:00:00+00:00\n",
            "0.4.255 soon\n",
        ] {
            std::fs::write(&marker, text).expect("written");
            assert!(!lately("agent-v0.4.255", 1), "{text:?}");
        }
    }

    /// A release that is not installed is installed as ever, held or not: an
    /// update that failed (#5125), the first try, and the release after a held one.
    #[test]
    fn a_release_that_is_not_installed_goes_in_as_before() {
        for products in [
            vec![],
            vec![product(Flavour::PerMachine, "0.4.254")],
            // Another flavour's product says nothing about this one.
            vec![product(Flavour::PerUser, "0.4.255")],
            vec![InstalledProduct {
                version: None,
                ..product(Flavour::PerMachine, "")
            }],
        ] {
            // A push that names it too: a release held BACK (#5125) is not installed.
            for asker in &[Asker::Timer, Asker::PUSH, Asker::ByName] {
                let hold = || panic!("not asked: nothing is installed at that release");
                let lately = || panic!("not asked: nothing is installed at that release");
                let to = "agent-v0.4.255";
                assert_eq!(
                    next(to, "0.4.254", &products, asker, true, hold, lately),
                    Next::Go
                );
            }
        }
        // Held at 0.4.255 while 0.4.256 is out.
        let there = [product(Flavour::PerMachine, "0.4.255")];
        assert_eq!(asked("agent-v0.4.256", &there, true, true), Next::Go);
    }

    /// A wait on a virtual clock: `held_for` is how long the file stays open.
    fn waited(held_for: Duration) -> (Waited, u32) {
        let now = Cell::new(Duration::ZERO);
        let looks = Cell::new(0);
        let out = wait_until_let_go(
            || {
                looks.set(looks.get() + 1);
                if now.get() < held_for {
                    vec!["roomlerd.exe"]
                } else {
                    vec![]
                }
            },
            LET_GO_BOUND,
            || now.get(),
            |d| now.set(now.get() + d),
        );
        (out, looks.get())
    }

    #[test]
    fn nothing_held_costs_one_look_and_no_pause() {
        let (out, looks) = waited(Duration::ZERO);
        assert_eq!((looks, out.took), (1, Duration::ZERO));
        assert_eq!(out.words(), None);
    }

    #[test]
    fn a_short_hold_is_waited_out_and_a_long_one_is_not() {
        let (out, _) = waited(Duration::from_secs(4));
        assert!(
            out.left.is_empty() && out.took < Duration::from_secs(5),
            "{out:?}"
        );
        let said = out.words().expect("something was held");
        assert!(
            said.contains("roomlerd.exe") && said.contains("let go"),
            "{said}"
        );

        let (out, _) = waited(Duration::from_secs(3600));
        assert_eq!((out.left.len(), out.took), (1, LET_GO_BOUND));
        let said = out.words().expect("something is held");
        assert!(said.contains("next restart of Windows"), "{said}");
    }

    /// What finishes it is the same `msiexec /i`, told to put older files right,
    /// and still never a restart of Windows.
    #[test]
    fn the_finishing_run_reinstalls_and_restarts_nothing() {
        let argv = crate::updater::msiexec_argv_with_properties(
            Path::new("C:\\staged\\r.msi"),
            crate::updater::WindowsInstallFlavour::PerMachine,
            &[FINISH_PROPERTY],
        );
        assert_eq!(argv.last().map(String::as_str), Some("REINSTALL=ALL"));
        assert!(argv.contains(&"/norestart".to_string()), "{argv:?}");
    }

    /// The stop, this wait and the other bounded steps stay well inside the time
    /// after which an update's watcher ends its installer.
    #[test]
    fn the_wait_is_a_small_part_of_an_installers_time() {
        assert!(LET_GO_BOUND * 10 <= crate::post_install::INSTALLER_BUDGET);
    }

    /// Every program and library of the per-Machine package, and nothing else.
    #[test]
    fn the_files_are_the_packages() {
        let wxs = include_str!("../wix-perMachine/main.wxs");
        let mut packed: Vec<&str> = wxs
            .split("Name='")
            .skip(1)
            .filter_map(|rest| rest.split('\'').next())
            .filter(|name| name.ends_with(".exe") || name.ends_with(".dll"))
            .collect();
        let mut ours = PROGRAM_FILES.to_vec();
        packed.sort_unstable();
        ours.sort_unstable();
        assert_eq!(packed, ours);
    }

    /// [`hold`] of a file that this test does not hold: Windows or a virus scanner can have
    /// any file open for a moment, this test's own program too, so it gets a few seconds.
    #[cfg(target_os = "windows")]
    fn settled(path: &Path) -> Hold {
        let began = std::time::Instant::now();
        loop {
            let now = hold(path);
            if now != Hold::Held || began.elapsed() >= Duration::from_secs(10) {
                return now;
            }
            std::thread::sleep(LET_GO_POLL);
        }
    }

    /// The probe is the right Windows Installer needs: a handle that shares
    /// deletes does not hold a file, one that does not does, and a program that
    /// runs from the file, as this test does, does not.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_handle_that_does_not_share_deletes_holds_a_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().expect("a folder");
        let file = dir.path().join("roomlerd.exe");
        std::fs::write(&file, b"x").expect("written");
        assert_eq!(settled(&file), Hold::Free);
        assert!(!is_held(&dir.path().join("not-there.exe")));
        for (share, held) in [(0x1, true), (0x1 | 0x2, true), (0x1 | 0x2 | 0x4, false)] {
            let reader = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(share)
                .open(&file)
                .expect("opened");
            if held {
                assert!(is_held(&file), "share {share:#x}");
            } else {
                assert_eq!(settled(&file), Hold::Free, "share {share:#x}");
            }
            drop(reader);
            assert_eq!(settled(&file), Hold::Free, "let go, share {share:#x}");
        }
        let this = std::env::current_exe().expect("this program");
        assert_ne!(settled(&this), Hold::Held);
        assert_eq!(wait_for_ours(dir.path()).left, Vec::<&str>::new());
        // A name Windows gives with its long prefix, and a folder.
        let long = std::fs::canonicalize(&file).expect("its full name");
        assert!(long.to_string_lossy().starts_with(r"\\?\"), "{long:?}");
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(&file)
            .expect("opened");
        assert_eq!(hold(&long), Hold::Held);
        drop(reader);
        assert_eq!(settled(&long), Hold::Free);
        assert_eq!(hold(dir.path()), Hold::Unknown, "no file");
        // One of Windows' own, which this account may read and not delete.
        let windows = std::env::var_os("SystemRoot").expect("a Windows folder");
        let theirs = Path::new(&windows).join(r"System32\ntdll.dll");
        assert_eq!(hold(&theirs), Hold::Unknown);
    }

    /// A reader of `path` that shares everything and has an oplock on it. Ends with the
    /// drop.
    #[cfg(target_os = "windows")]
    struct Told {
        reader: Option<std::fs::File>,
        /// Windows writes its answer here until the reader's handle is closed.
        _asked: Box<windows_sys::Win32::System::IO::OVERLAPPED>,
    }

    #[cfg(target_os = "windows")]
    impl Told {
        const BATCH: u32 = 0x0009_0008;
        const FILTER: u32 = 0x0009_005C;

        fn about(path: &Path, oplock: u32) -> Self {
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
            use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
            let reader = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0x1 | 0x2 | 0x4)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .open(path)
                .expect("opened");
            // SAFETY: zeroes are a valid OVERLAPPED.
            let mut asked: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
            // SAFETY: the handle is open for overlapped calls, and `asked` lives longer.
            let done = unsafe {
                DeviceIoControl(
                    reader.as_raw_handle().cast(),
                    oplock,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut *asked,
                )
            };
            let error = std::io::Error::last_os_error().raw_os_error();
            assert_eq!(
                (done, error),
                (0, Some(ERROR_IO_PENDING as i32)),
                "granted: Windows answers it when somebody else opens the file"
            );
            Self {
                reader: Some(reader),
                _asked: asked,
            }
        }
    }

    #[cfg(target_os = "windows")]
    impl Drop for Told {
        fn drop(&mut self) {
            drop(self.reader.take());
            // The handle's end answers the call; the memory it writes to goes after that.
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// #5132 — a look at the file never waits for another program.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_look_at_the_file_never_waits_for_another_program() {
        const WITHIN: Duration = Duration::from_secs(5);
        let looked = |path: &Path| {
            let (tx, rx) = std::sync::mpsc::channel();
            let path = path.to_path_buf();
            std::thread::spawn(move || tx.send(hold(&path)));
            rx.recv_timeout(WITHIN).ok()
        };
        let dir = tempfile::tempdir().expect("a folder");
        let this = std::env::current_exe().expect("this program");
        for name in ["a plain file.exe", "roomlerd.exe"] {
            let file = dir.path().join(name);
            std::fs::copy(&this, &file).expect("copied");
            for (what, oplock) in [("batch", Told::BATCH), ("filter", Told::FILTER)] {
                let told = Told::about(&file, oplock);
                let said = looked(&file);
                let began = std::time::Instant::now();
                drop(told);
                assert_eq!(said, Some(Hold::Held), "{name}, {what}");
                assert!(began.elapsed() < WITHIN);
                assert_eq!(looked(&file), Some(Hold::Free), "{name}, {what}: let go");
            }
        }
    }
}
