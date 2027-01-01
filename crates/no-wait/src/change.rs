// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! A change by handle that never waits for another program that has the file
//! open: a delete, a rename, a DACL set.
//!
//! [`change`] ends one at its limit: one thread of this process ([`Canceller`])
//! cancels what is still under way then (`CancelIoEx`), and the file is as it
//! was.
//!
//! - A cancelled change is followed by a question, [`others_have`]: somebody
//!   there is [`Held`]. Nobody there means that the disk was slow, for a cancel
//!   reaches a free change as well (measured), and it is made once more.
//! - ⚠️ A change is told by what it answered itself, never by the cancel: one
//!   that ended while it was being cancelled is done.
//! - ⚠️ A rename onto a name goes through a handle whose calls do not wait for each
//!   other, one opened without `FILE_SYNCHRONOUS_IO_NONALERT`: beside a program that
//!   has the file at that name, Windows 10 takes a cancel through no other (measured;
//!   Windows 11 takes both). So [`change_onto`] makes an open of its own for it, and
//!   hands that to the caller. Where Windows refuses that open, nothing is renamed.
//! - ⚠️ Nothing is changed while that thread does not run.
//! - ⚠️ The thread stays for as long as the process, and it runs this code. A library
//!   that a foreign program unloads (the MSI's custom actions) calls
//!   [`end_the_thread`] before it returns to that program.

use std::fs::File;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_MODE_INFORMATION, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_ALERT,
    FILE_SYNCHRONOUS_IO_NONALERT, FileModeInformation, NtQueryInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_IO_PENDING, ERROR_NOT_SUPPORTED,
    ERROR_OPERATION_ABORTED, HANDLE, NTSTATUS, STATUS_CANCELLED,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO, FileStandardInfo,
    GetFileInformationByHandleEx, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, IO_STATUS_BLOCK, OVERLAPPED,
};

use crate::{Deadline, EVERYTHING, Held, is_held, nt_name, open_named};

/// What a change has at least, whatever is left of its pass: a free one is made
/// in far less.
pub const CHANGE_HAS: Duration = Duration::from_millis(50);

/// What the changes of one pass have together after its [`Deadline`], each its
/// [`CHANGE_HAS`]. Later in that pass a file that another program has is not
/// asked for any more; one that nobody has is changed all the same.
pub const CHANGES_HAVE: Duration = Duration::from_secs(1);

/// The second try, for a change that was cancelled with nobody there.
const SLOW_DISK: Duration = Duration::from_secs(2);

/// Between two cancels of one change: the first may come before the change has
/// begun, and finds nothing then.
const CANCEL_AGAIN: Duration = Duration::from_millis(10);

/// How long the first change waits for the [`Canceller`] to run.
const COMES_UP: Duration = Duration::from_secs(1);

/// What a change answers: an `io::Result`, or the `NTSTATUS` of a failure.
pub trait Answer {
    fn was_cancelled(&self) -> bool;

    /// What a change answers that was not begun: `e`, Windows' own answer to the open
    /// that it goes through.
    fn refused(e: std::io::Error) -> Self;
}

impl<T> Answer for std::io::Result<T> {
    fn was_cancelled(&self) -> bool {
        let code = self.as_ref().err().and_then(std::io::Error::raw_os_error);
        code == Some(ERROR_OPERATION_ABORTED as i32)
    }

    fn refused(e: std::io::Error) -> Self {
        Err(e)
    }
}

impl<T> Answer for Result<T, NTSTATUS> {
    fn was_cancelled(&self) -> bool {
        matches!(self, Err(STATUS_CANCELLED))
    }

    fn refused(e: std::io::Error) -> Self {
        /// `NTSTATUS_FROM_WIN32`: `RtlNtStatusToDosError` gives the same code back.
        const FROM_WIN32: u32 = 0xC007_0000;
        let code = e.raw_os_error().map_or(ERROR_ACCESS_DENIED, |e| e as u32);
        Err((FROM_WIN32 | code) as NTSTATUS)
    }
}

/// `act`, one change of what `file` has open, through that handle: what it
/// answers, or [`Held`] where another program has the file and has not let go
/// of it by `until`. A change has 50 ms at least, and all of one pass have 1 s
/// ([`CHANGES_HAVE`]). The file is as it was then.
///
/// ⚠️ `act` makes one call to Windows through `file` and answers what it said.
/// It is called a second time where it was cancelled with nobody there.
pub fn change<R: Answer>(file: &File, until: Deadline, act: impl FnMut() -> R) -> Result<R, Held> {
    change_asking(file, || others_have(file, ""), until, act)
}

/// [`change`] of something that another file is in the way of as well, as the
/// one at the name of a rename: `there` says whether another program has that
/// one ([`others_have`]).
///
/// ⚠️ `act` makes its call through the handle it is given, never through `file`: what
/// `file` has open is opened once more for it, so that the call can be ended on every
/// Windows (the module's words). Where Windows refuses that, as access to a file that has
/// been sealed since, its refusal is the answer ([`Answer::refused`]), and nothing is
/// changed.
pub fn change_onto<R: Answer>(
    file: &File,
    there: impl Fn() -> bool,
    until: Deadline,
    act: impl FnMut(&File) -> R,
) -> Result<R, Held> {
    onto(file, || to_be_ended(file, until), there, until, act)
}

/// [`change_onto`], where `own` makes the open that the change goes through.
fn onto<R: Answer>(
    file: &File,
    own: impl Fn() -> std::io::Result<File>,
    there: impl Fn() -> bool,
    until: Deadline,
    act: impl FnMut(&File) -> R,
) -> Result<R, Held> {
    let through = || match own() {
        Ok(own) => {
            debug_assert!(
                !waits_its_turn(&own),
                "Windows 10 does not end a rename through this handle"
            );
            Ok(Some(own))
        }
        // ⚠️ Through `file` itself only where the file system does not know the way we
        // ask, and with nobody at the name: Windows 10 may not end that rename, and
        // then none of this process.
        Err(e) if !is_unknown(e.raw_os_error()) => Err(e),
        Err(_) if there() => Err(Held.into()),
        Err(_) => Ok(None),
    };
    let others = || others_have(file, "") || there();
    match changing(file, through, others, || true, until, act)? {
        Some(answer) => Ok(answer),
        None => Err(Held),
    }
}

/// What `file` has open, a file, a folder or a link, once more by its handle, for its
/// rename or its delete: one whose calls do not wait for each other. ⚠️ For `DELETE`
/// alone: that much the folder may allow where the file, sealed since it was made,
/// allows nothing.
pub fn to_be_ended(file: &File, until: Deadline) -> std::io::Result<File> {
    open_named(
        file.as_raw_handle() as HANDLE,
        &mut [],
        FILE_OPEN,
        DELETE,
        EVERYTHING,
        // ⚠️ No `FILE_SYNCHRONOUS_IO_NONALERT`.
        FILE_OPEN_REPARSE_POINT,
        until,
    )
}

/// Whether the calls through `file` wait for each other (`FILE_SYNCHRONOUS_IO_*`), as
/// they do through every handle of the standard library's.
fn waits_its_turn(file: &File) -> bool {
    let mut mode = FILE_MODE_INFORMATION { Mode: 0 };
    // SAFETY: a plain-data struct the call fills in; zeroes are valid.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: a live handle; `mode` is the struct the class names, alive across the
    // call.
    let status = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle() as HANDLE,
            &mut io,
            (&raw mut mode).cast(),
            std::mem::size_of::<FILE_MODE_INFORMATION>() as u32,
            FileModeInformation,
        )
    };
    status < 0 || mode.Mode & (FILE_SYNCHRONOUS_IO_ALERT | FILE_SYNCHRONOUS_IO_NONALERT) != 0
}

/// [`change`], where `others` says after a cancel whether another program has
/// the file: for a caller whose own opens [`others_have`] would count.
pub(crate) fn change_asking<R: Answer>(
    file: &File,
    others: impl FnMut() -> bool,
    until: Deadline,
    mut act: impl FnMut() -> R,
) -> Result<R, Held> {
    match changing(file, || Ok(None), others, || true, until, |_| act())? {
        Some(answer) => Ok(answer),
        None => Err(Held),
    }
}

/// [`change`], with `still` asked right before each time it is made.
/// `Ok(None)`: it said no, and nothing was done.
pub fn change_while<R: Answer>(
    file: &File,
    still: impl FnMut() -> bool,
    until: Deadline,
    mut act: impl FnMut() -> R,
) -> Result<Option<R>, Held> {
    let others = || others_have(file, "");
    changing(file, || Ok(None), others, still, until, |_| act())
}

/// `act` through what `through` opens for one try, or through `file` where it opens
/// nothing; its error is the answer. ⚠️ That open is closed before `others` is asked,
/// which would count it.
fn changing<R: Answer>(
    file: &File,
    through: impl Fn() -> std::io::Result<Option<File>>,
    mut others: impl FnMut() -> bool,
    mut still: impl FnMut() -> bool,
    until: Deadline,
    mut act: impl FnMut(&File) -> R,
) -> Result<Option<R>, Held> {
    // A pass over many files in use has an end. Not so for a folder, which the
    // question has no answer for: a pass changes few of them.
    if until.long_passed() && !is_folder(file) && others() {
        return Err(Held);
    }
    let mut again = false;
    loop {
        if !still() {
            return Ok(None);
        }
        let answer = {
            let own = match through() {
                Ok(own) => own,
                Err(e) if is_held(&e) => return Err(Held),
                Err(e) => return Ok(Some(R::refused(e))),
            };
            let goes = own.as_ref().unwrap_or(file);
            let left = until.0.saturating_duration_since(Instant::now());
            let limit = if again {
                SLOW_DISK
            } else {
                CHANGE_HAS.max(left)
            };
            let _under_way = CANCELLER.watch(goes, limit)?;
            act(goes)
        };
        if !answer.was_cancelled() {
            return Ok(Some(answer));
        }
        if others() {
            return Err(Held);
        }
        if again {
            return Ok(Some(answer));
        }
        again = true;
    }
}

/// Whether `file` is a folder, by its handle, whatever that was opened for.
fn is_folder(file: &File) -> bool {
    let mut info = FILE_STANDARD_INFO {
        AllocationSize: 0,
        EndOfFile: 0,
        NumberOfLinks: 0,
        DeletePending: 0,
        Directory: 0,
    };
    // SAFETY: a live handle; `info` is the struct the class names, alive
    // across the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileStandardInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    ok != 0 && info.Directory != 0
}

/// Whether another program has the file `name` below the folder `root`, or,
/// with no name, what `root` itself has open: whether Windows would refuse this
/// process the file for itself (measured for every kind of oplock). Nobody is
/// asked to let go of it.
///
/// ⚠️ With no name, one open is `root`'s own, and a second one of ours counts as
/// another program's: a [`crate::Twice`] is [`crate::Twice::into_first`] before
/// a change. At a name, one plain open besides does not count.
///
/// ⚠️ It has no answer for a folder. That is `true`.
pub fn others_have(root: &File, name: &str) -> bool {
    let mut name: Vec<u16> = name.encode_utf16().collect();
    refused(root.as_raw_handle() as HANDLE, &mut name)
}

/// [`others_have`], of the file at the full path `path`.
pub(crate) fn others_have_at(path: &Path) -> bool {
    refused(std::ptr::null_mut(), &mut nt_name(path))
}

fn refused(root: HANDLE, name: &mut [u16]) -> bool {
    // ⚠️ Not a handle whose calls wait: the request would.
    let opened = open_named(
        root,
        name,
        FILE_OPEN,
        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        EVERYTHING,
        FILE_OPEN_REPARSE_POINT,
        Deadline::one_ask(),
    );
    let file = match opened {
        Ok(file) => file,
        Err(e) => return is_held(&e),
    };
    const FSCTL_REQUEST_OPLOCK: u32 = 0x9_0240;
    /// `REQUEST_OPLOCK_INPUT_BUFFER`: version 1, 12 bytes; read and write
    /// caching; a request.
    const FOR_ITSELF: [u32; 3] = [1 | (12 << 16), 5, 1];
    let mut said = [0u32; 6];
    // SAFETY: a plain-data struct; zeroes are valid.
    let mut asked: OVERLAPPED = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: a live handle opened for overlapped I/O. The request writes to
    // `said` and `asked` until it has ended, which is waited for below.
    let done = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_REQUEST_OPLOCK,
            FOR_ITSELF.as_ptr().cast(),
            std::mem::size_of_val(&FOR_ITSELF) as u32,
            said.as_mut_ptr().cast(),
            std::mem::size_of_val(&said) as u32,
            std::ptr::null_mut(),
            &mut asked,
        )
    };
    let code = std::io::Error::last_os_error().raw_os_error();
    if done == 0 && code == Some(ERROR_IO_PENDING as i32) {
        let mut bytes = 0;
        // SAFETY: the handle and the request it belongs to, both alive.
        unsafe {
            CancelIoEx(handle, &asked);
            GetOverlappedResult(handle, &asked, &mut bytes, 1);
        }
        return false;
    }
    // A file system on which nobody can have a file for itself says so.
    !is_unknown(code)
}

/// Whether `code` is what a file system says that does not know what it is asked.
fn is_unknown(code: Option<i32>) -> bool {
    let unknown = [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED];
    unknown.iter().any(|u| code == Some(*u as i32))
}

/// Ends the thread that the first [`change`] of this process started, and comes back
/// once it is gone, or at once where there is none. The next change starts it again.
///
/// For a library that is unloaded while its process goes on: nothing of this crate
/// runs on any thread but the caller's then. ⚠️ With every change of the caller's
/// over: the thread stays for one that is under way.
pub fn end_the_thread() {
    CANCELLER.end();
}

/// The thread that ends the changes of this process at their limits, one for
/// all of them. It starts with the first change, and is there from then on
/// ([`end_the_thread`] apart): also while no thread can start.
struct Canceller {
    list: Mutex<List>,
    /// A change is there that is due before all others.
    sooner: Condvar,
    comes_up: Condvar,
}

struct List {
    under_way: Vec<(Instant, Arc<Slot>)>,
    /// When the thread looks next of its own accord.
    looks_at: Option<Instant>,
    started: bool,
    up: bool,
    /// What [`Canceller::end`] waits for.
    thread: Option<JoinHandle<()>>,
    /// The thread goes as soon as nothing is under way.
    goes: bool,
}

/// One change: the handle it goes through, until it has ended.
struct Slot(Mutex<Option<usize>>);

static CANCELLER: Canceller = Canceller::new();

/// What a thread that panicked left behind is as good as before: no lock here
/// is held over anything that can.
fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A change under way. ⚠️ It is over before this is gone: no cancel reaches the
/// handle any more, which may be closed then or go on to something else.
struct UnderWay {
    of: &'static Canceller,
    slot: Arc<Slot>,
}

impl Canceller {
    const fn new() -> Self {
        Self {
            list: Mutex::new(List {
                under_way: Vec::new(),
                looks_at: None,
                started: false,
                up: false,
                thread: None,
                goes: false,
            }),
            sooner: Condvar::new(),
            comes_up: Condvar::new(),
        }
    }

    /// The change through `file` that begins now is cancelled in `limit`.
    /// [`Held`]: the thread does not run, so nothing is to be changed.
    fn watch(&'static self, file: &File, limit: Duration) -> Result<UnderWay, Held> {
        let start = || {
            std::thread::Builder::new()
                .name("no-wait".into())
                .stack_size(64 * 1024)
                .spawn(|| self.run())
        };
        // One lock from here on: the thread that is up does not go in between.
        let mut list = self.up(start).ok_or(Held)?;
        let slot = Arc::new(Slot(Mutex::new(Some(file.as_raw_handle() as usize))));
        let due = Instant::now() + limit;
        list.under_way.push((due, Arc::clone(&slot)));
        if list.looks_at.is_none_or(|at| due < at) {
            self.sooner.notify_one();
        }
        drop(list);
        Ok(UnderWay { of: self, slot })
    }

    /// The list, where the thread runs, started now if it has not been yet. One that
    /// cannot be started is started by the next change.
    fn up(
        &self,
        start: impl FnOnce() -> std::io::Result<JoinHandle<()>>,
    ) -> Option<MutexGuard<'_, List>> {
        let mut list = lock(&self.list);
        if list.up {
            return Some(list);
        }
        if !list.started {
            list.thread = Some(start().ok()?);
            list.started = true;
        }
        let waits = self.comes_up.wait_timeout_while(list, COMES_UP, |l| !l.up);
        let list = waits.unwrap_or_else(PoisonError::into_inner).0;
        list.up.then_some(list)
    }

    /// [`end_the_thread`]. One that has not come up yet goes as it does.
    fn end(&self) {
        let thread = {
            let mut list = lock(&self.list);
            let Some(thread) = list.thread.take() else {
                return;
            };
            list.goes = true;
            self.sooner.notify_one();
            thread
        };
        // Until Windows has ended it: its last steps are this module's code too.
        let _ = thread.join();
    }

    fn run(&self) {
        let mut list = lock(&self.list);
        list.up = true;
        self.comes_up.notify_all();
        loop {
            if list.goes && list.under_way.is_empty() {
                (list.goes, list.started, list.up) = (false, false, false);
                return;
            }
            let now = Instant::now();
            let mut due = Vec::new();
            for (at, slot) in &mut list.under_way {
                if *at <= now {
                    due.push(Arc::clone(slot));
                    *at = now + CANCEL_AGAIN;
                }
            }
            if !due.is_empty() {
                // ⚠️ Not under the list's lock: only the one change waits for
                // its cancel.
                drop(list);
                due.iter().for_each(|slot| slot.cancel());
                list = lock(&self.list);
                continue;
            }
            list.looks_at = list.under_way.iter().map(|(at, _)| *at).min();
            list = match list.looks_at {
                Some(at) => {
                    let left = at.saturating_duration_since(now);
                    let woken = self.sooner.wait_timeout(list, left);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let woken = self.sooner.wait(list);
                    woken.unwrap_or_else(PoisonError::into_inner)
                }
            };
        }
    }
}

impl Slot {
    fn cancel(&self) {
        // Held over the one call, so that the handle stays this change's.
        if let Some(handle) = *lock(&self.0) {
            // SAFETY: a handle that its change keeps open until the slot is
            // empty. What the call answers says nothing about the change.
            unsafe { CancelIoEx(handle as HANDLE, std::ptr::null()) };
        }
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        lock(&self.slot.0).take();
        lock(&self.of.list)
            .under_way
            .retain(|(_, slot)| !Arc::ptr_eq(slot, &self.slot));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FILE_RENAME_INFO, FileDispositionInfo, FileRenameInfo,
        SetFileInformationByHandle,
    };

    use super::*;
    use crate::test_support::{Holder, Kind, NOBODYS, done_beside, until_asked, within};
    use crate::{FILE_NON_DIRECTORY_FILE, again, open};

    /// What a call that must not wait may take on a busy runner.
    const AT_ONCE: Duration = Duration::from_secs(3);
    /// Time enough for a change to reach whoever has the file, there too.
    const IS_ASKED: Duration = Duration::from_millis(500);
    const DELETE: u32 = 0x1_0000;

    fn file(dir: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, name).expect("write the file");
        path
    }

    fn to_change(path: &Path) -> File {
        let until = Deadline::after(AT_ONCE);
        let access = DELETE | SYNCHRONIZE;
        open(path, access, EVERYTHING, FILE_NON_DIRECTORY_FILE, until).expect("opens")
    }

    fn delete(file: &File) -> std::io::Result<()> {
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: a live handle opened with DELETE; `info` is the struct the
        // class names, alive across the call.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&raw const info).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// `file` renamed to `to`, a full path, over what is there.
    fn rename(file: &File, to: &Path) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt as _;
        let name: Vec<u16> = to.as_os_str().encode_wide().collect();
        let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
        let mut buf = vec![0u64; size.div_ceil(8)];
        let info: *mut FILE_RENAME_INFO = buf.as_mut_ptr().cast();
        // SAFETY: `buf` is `size` zeroed bytes, aligned for the struct and
        // long enough for it and the name; the handle is live and has DELETE.
        let ok = unsafe {
            (*info).Anonymous.ReplaceIfExists = 1;
            (*info).FileNameLength = (name.len() * 2) as u32;
            let at = (&raw mut (*info).FileName).cast::<u16>();
            std::ptr::copy_nonoverlapping(name.as_ptr(), at, name.len());
            SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileRenameInfo,
                info.cast(),
                size as u32,
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn cancelled<T>() -> std::io::Result<T> {
        Err(std::io::Error::from_raw_os_error(
            ERROR_OPERATION_ABORTED as i32,
        ))
    }

    /// Whether a change, on a thread of its own, was ended at its limit.
    fn ended<T>(changed: &Option<Result<T, Held>>) -> bool {
        matches!(changed, Some(Err(Held)))
    }

    /// Whoever has the file, a delete and a rename of it end, and the file is as
    /// it was where they did not go through.
    #[test]
    fn a_change_never_waits_for_a_program_that_has_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        for renamed in [false, true] {
            for kind in [Kind::Rh, Kind::R, Kind::Level2] {
                let path = file(&dir, &format!("{kind:?}-{renamed}"));
                let to = dir.path().join(format!("{kind:?}-to"));
                let holder = Holder::of(&path, kind);
                let once = || {
                    let (ours, aside) = (to_change(&path), to.clone());
                    done_beside(Some(&holder), AT_ONCE, move || {
                        change(&ours, Deadline::after(IS_ASKED), || {
                            if renamed {
                                rename(&ours, &aside)
                            } else {
                                delete(&ours)
                            }
                        })
                        .map(|done| done.map_err(|e| e.to_string()))
                    })
                };
                let changed = if kind == Kind::Rh {
                    until_asked(&holder, ended, once)
                } else {
                    // Nobody's leave is needed: one that was ended was slow.
                    again(Deadline::after(NOBODYS), ended, once)
                };
                let changed = changed.unwrap_or_else(|| panic!("{kind:?}: it waited"));
                let what = format!("{kind:?}, renamed: {renamed}");
                if kind == Kind::Rh {
                    assert_eq!(changed, Err(Held), "{what}");
                    assert!(holder.was_asked(), "{what}");
                    drop(holder);
                    assert!(path.exists() && !to.exists(), "{what}");
                    let again = to_change(&path);
                    let done = change(&again, Deadline::one_ask(), || delete(&again));
                    done.expect("nobody has it").expect("deleted");
                } else {
                    assert_eq!(changed, Ok(Ok(())), "{what}");
                    drop(holder);
                }
                assert!(!path.exists(), "{what}");
                let _ = std::fs::remove_file(&to);
            }
        }
    }

    /// The one at the name of a rename is in its way as well, and is as it was.
    #[test]
    fn a_rename_never_waits_for_a_program_that_has_the_file_at_the_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        for kind in Kind::ALL {
            let path = file(&dir, &format!("{kind:?}"));
            let to = file(&dir, &format!("{kind:?}-to"));
            let holder = Holder::of(&to, kind);
            let renamed = until_asked(&holder, ended, || {
                let (ours, onto) = (to_change(&path), to.clone());
                let name = onto.file_name().unwrap().to_str().unwrap().to_owned();
                let folder = folder(dir.path());
                done_beside(Some(&holder), AT_ONCE, move || {
                    let there = || others_have(&folder, &name);
                    let until = Deadline::after(IS_ASKED);
                    change_onto(&ours, there, until, |own| rename(own, &onto))
                        .map(|done| done.map_err(|e| e.to_string()))
                })
            });
            assert_eq!(renamed, Some(Err(Held)), "{kind:?}");
            assert!(holder.was_asked(), "{kind:?}");
            drop(holder);
            assert_eq!(
                std::fs::read_to_string(&to).unwrap(),
                format!("{kind:?}-to")
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{kind:?}"));
        }
    }

    /// A rename goes through an open of its own, of a file and of a folder, whose calls
    /// do not wait for each other: the one kind that Windows 10 ends beside a program
    /// at the name. It is closed by the time that somebody asks who has the file.
    #[test]
    fn a_rename_goes_through_an_open_that_every_windows_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir, "a");
        drop(Holder::of(&path, Kind::Batch));
        let ours = to_change(&path);
        assert!(waits_its_turn(&ours), "ours do, so the question can tell");
        let (asked, mut through) = (AtomicUsize::new(0), Vec::new());
        let there = || {
            asked.fetch_add(1, SeqCst);
            others_have(&ours, "")
        };
        let done = change_onto(&ours, there, Deadline::one_ask(), |own| {
            through.push(waits_its_turn(own));
            cancelled::<()>()
        });
        assert!(done.expect("nobody has it").was_cancelled());
        assert_eq!(through, [false, false]);
        assert_eq!(asked.load(SeqCst), 2);

        let (below, to) = (dir.path().join("folder"), dir.path().join("renamed"));
        std::fs::create_dir(&below).expect("make the folder");
        let until = Deadline::after(AT_ONCE);
        let ours = open(&below, DELETE | SYNCHRONIZE, EVERYTHING, 0, until).expect("opens");
        let done = change_onto(
            &ours,
            || false,
            until,
            |own| {
                assert!(!waits_its_turn(own));
                rename(own, &to)
            },
        );
        done.expect("nobody has it").expect("renamed");
        assert!(to.is_dir() && !below.exists());
    }

    /// Of a file with two names, the one goes that it was opened by.
    #[test]
    fn a_rename_takes_the_name_that_the_file_was_opened_by() {
        let dir = tempfile::tempdir().expect("tempdir");
        for by in ["one", "other"] {
            let names = ["one", "other"].map(|name| dir.path().join(format!("{by}-{name}")));
            std::fs::write(&names[0], by).expect("write the file");
            std::fs::hard_link(&names[0], &names[1]).expect("a second name");
            let ours = to_change(&dir.path().join(format!("{by}-{by}")));
            let to = dir.path().join(format!("{by}-to"));
            let until = Deadline::after(AT_ONCE);
            let done = change_onto(&ours, || false, until, |own| rename(own, &to));
            done.expect("nobody has it").expect("renamed");
            let left = names.map(|name| name.exists());
            assert_eq!(left, [by != "one", by != "other"], "{by}");
            assert_eq!(std::fs::read_to_string(&to).unwrap(), by);
        }
    }

    fn icacls(at: &Path, args: &[&str]) {
        let mut icacls = std::process::Command::new("icacls");
        let done = icacls.arg(at).args(args).output().expect("icacls runs");
        assert!(done.status.success(), "{done:?}");
    }

    /// A folder in which this account has `rights` (`icacls`), and nobody else any.
    fn folder_with(rights: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut whoami = std::process::Command::new("whoami");
        let whoami = whoami.args(["/user", "/fo", "csv", "/nh"]).output();
        let me = String::from_utf8_lossy(&whoami.expect("whoami runs").stdout).into_owned();
        let me = me
            .trim()
            .rsplit('"')
            .nth(1)
            .expect("our own SID")
            .to_owned();
        let grant = format!("*{me}:(OI)(CI){rights}");
        // A new folder may come with entries of its own, as on CI's runner.
        icacls(dir.path(), &["/reset"]);
        icacls(dir.path(), &["/inheritance:r", "/grant:r", &grant]);
        dir
    }

    /// `a` in `dir`, a file or a folder, open for its rename, and then sealed for this
    /// account as well.
    fn sealed(dir: &tempfile::TempDir, folder: bool) -> File {
        let path = dir.path().join("a");
        let made = match folder {
            true => std::fs::create_dir(&path),
            false => std::fs::write(&path, "a"),
        };
        made.expect("make it");
        let until = Deadline::after(AT_ONCE);
        let ours = open(&path, DELETE | SYNCHRONIZE, EVERYTHING, 0, until).expect("opens");
        icacls(&path, &["/inheritance:r"]);
        let no = std::fs::read(&path).expect_err("nobody may read it");
        assert_eq!(no.kind(), std::io::ErrorKind::PermissionDenied);
        ours
    }

    /// A file or a folder that has been sealed since it was opened, for this account as
    /// well, goes the same way where its folder lets this account delete in it.
    #[test]
    fn a_rename_of_a_file_that_is_sealed_goes_through_such_an_open() {
        for folder in [false, true] {
            let dir = folder_with("F");
            let (ours, to) = (sealed(&dir, folder), dir.path().join("b"));
            let until = Deadline::after(AT_ONCE);
            let done = change_onto(&ours, || true, until, |own| rename(own, &to));
            // The folder's own clean-up may not open it.
            delete(&ours).expect("deleted");
            done.expect("opened once more").expect("renamed");
        }
    }

    /// Where the folder does not, Windows' refusal is the answer, whether somebody is at
    /// the name or not: no rename is tried, and nobody is asked for anything.
    #[test]
    fn a_rename_of_a_file_that_is_sealed_is_refused_without_such_an_open() {
        for kind in [None, Some(Kind::Batch), Some(Kind::Rh)] {
            let dir = folder_with("M");
            let (ours, to) = (sealed(&dir, false), dir.path().join("b"));
            let holder = kind.map(|kind| Holder::of(&file(&dir, "b"), kind));
            let refused = std::cell::Cell::new(true);
            let there = || {
                refused.set(false);
                others_have_at(&to)
            };
            let done = change_onto(&ours, there, Deadline::after(AT_ONCE), |own| {
                refused.set(false);
                rename(own, &to)
            });
            let asked = holder.as_ref().is_some_and(Holder::was_asked);
            drop(holder);
            let left = ["a", "b"].map(|name| dir.path().join(name).exists());
            delete(&ours).expect("deleted");
            let e = done.expect("nobody has it").expect_err("refused");
            assert_eq!(
                e.raw_os_error(),
                Some(ERROR_ACCESS_DENIED as i32),
                "{kind:?}"
            );
            assert!(refused.get() && !asked, "{kind:?}");
            assert_eq!(left, [true, kind.is_some()], "{kind:?}");
        }
    }

    /// An `NTSTATUS` that stands for such a refusal is read as the code it was.
    #[test]
    fn a_refusal_is_the_same_as_a_status() {
        for code in [ERROR_ACCESS_DENIED, 2, 1392] {
            let e = std::io::Error::from_raw_os_error(code as i32);
            let status = <Result<(), NTSTATUS>>::refused(e).expect_err("a refusal");
            // SAFETY: a number in, a number out.
            assert_eq!(unsafe { RtlNtStatusToDosError(status) }, code);
        }
    }

    /// On a file system that does not know that open, it is asked who has the one at the
    /// name before the rename, which is then made as it can be: never one that nobody
    /// might end. Any other refusal of it is the answer.
    #[test]
    fn a_rename_without_an_open_of_its_own_asks_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ours = to_change(&file(&dir, "a"));
        let unknown = || {
            Err(std::io::Error::from_raw_os_error(
                ERROR_NOT_SUPPORTED as i32,
            ))
        };
        let mut tries = 0;
        let mut act = |through: &File| {
            assert!(std::ptr::eq(through, &ours));
            tries += 1;
            std::io::Result::Ok(())
        };
        let once = Deadline::one_ask();
        let there = onto(&ours, unknown, || true, once, &mut act);
        assert_eq!(there.map(|done| done.is_ok()), Err(Held));
        let nobody = onto(&ours, unknown, || false, once, &mut act);
        assert_eq!(nobody.map(|done| done.is_ok()), Ok(true));
        let itself = onto(&ours, || Err(Held.into()), || false, once, &mut act);
        assert_eq!(itself.map(|done| done.is_ok()), Err(Held));
        for somebody in [false, true] {
            let no = || {
                Err(std::io::Error::from_raw_os_error(
                    ERROR_ACCESS_DENIED as i32,
                ))
            };
            let refused = onto(&ours, no, || somebody, once, &mut act);
            let e = refused.expect("not held").expect_err("refused");
            assert_eq!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        }
        assert_eq!(tries, 1);
    }

    fn folder(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x200_0000;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        options.open(path).expect("opens the folder")
    }

    /// A program that lets go within the deadline is no reason to give up.
    #[test]
    fn a_program_that_lets_go_in_time_lets_the_change_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir, "a");
        let gone = Holder::of(&path, Kind::Rh).lets_go(Duration::from_millis(200));
        let ours = to_change(&path);
        let until = Deadline::after(Duration::from_secs(20));
        change(&ours, until, || delete(&ours))
            .expect("in time")
            .expect("deleted");
        gone.join().expect("the holder");
        drop(ours);
        assert!(!path.exists());
    }

    /// Two changes at once: the one with little time left does not wait for the
    /// other's.
    #[test]
    fn a_change_with_less_time_ends_before_one_that_began_earlier() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (long, short) = (file(&dir, "long"), file(&dir, "short"));
        let holders = [&long, &short].map(|path| Holder::of(path, Kind::Rh));
        let [ours, other] = [&long, &short].map(|path| to_change(path));
        let first = std::thread::spawn(move || {
            let until = Deadline::after(Duration::from_secs(20));
            change(&ours, until, || delete(&ours)).map(|done| done.is_ok())
        });
        while !holders[0].was_asked() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let second = within(AT_ONCE, move || {
            change(&other, Deadline::one_ask(), || delete(&other)).map(|done| done.is_ok())
        });
        assert_eq!(second, Some(Err(Held)));
        assert!(!first.is_finished());
        drop(holders);
        assert_eq!(first.join().expect("the first"), Ok(true));
    }

    /// Cancelled with nobody there: the disk was slow, and the change is made
    /// once more. Cancelled twice, it is an error as any other, never "held".
    #[test]
    fn a_change_that_was_only_slow_is_made_once_more() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir, "a");
        let ours = to_change(&path);
        let mut tries = 0;
        let done = change(&ours, Deadline::one_ask(), || {
            tries += 1;
            if tries == 1 { cancelled() } else { Ok(()) }
        });
        assert!(done.expect("nobody has it").is_ok());
        assert_eq!(tries, 2);
        let mut tries = 0;
        let done = change(&ours, Deadline::one_ask(), || {
            tries += 1;
            cancelled::<()>()
        });
        assert!(done.expect("nobody has it").was_cancelled());
        assert_eq!(tries, 2);
    }

    /// Whoever has the file open counts after a cancel, and so does one at the
    /// name of a rename. The change is not made again then.
    #[test]
    fn a_cancelled_change_beside_another_program_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir, "a");
        let ours = to_change(&path);
        let mut tries = 0;
        let mut act = || {
            tries += 1;
            cancelled::<()>()
        };
        let there = change_onto(&ours, || true, Deadline::one_ask(), |_| act());
        assert_eq!(there.map(|done| done.is_ok()), Err(Held));
        let reader = File::open(&path).expect("reads");
        let read = change(&ours, Deadline::one_ask(), &mut act);
        assert_eq!(read.map(|done| done.is_ok()), Err(Held));
        assert_eq!(tries, 2);
        drop(reader);
        assert!(!others_have(&ours, ""));
        let folder = folder(dir.path());
        assert!(others_have(&folder, ""), "no answer for a folder");
        assert!(!others_have(&folder, "nobody's"), "not there");
    }

    /// A change that went through and was cancelled too late is done.
    #[test]
    fn a_change_is_told_by_its_own_answer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir, "a");
        let ours = to_change(&path);
        let reader = File::open(&path).expect("reads");
        let went = std::cell::Cell::new(false);
        // Ended before it had gone through, the delete itself was slow.
        let slow = |done: &Result<_, _>| done.is_err() && !went.get();
        let done = again(Deadline::after(NOBODYS), slow, || {
            change(&ours, Deadline::one_ask(), || {
                let done = delete(&ours);
                went.set(done.is_ok());
                std::thread::sleep(CHANGE_HAS * 4);
                done
            })
        });
        assert_eq!(done.map(|done| done.is_ok()), Ok(true));
        drop((ours, reader));
        assert!(!path.exists());
    }

    /// `still` is asked before each try, and its no ends the change.
    #[test]
    fn what_a_change_depends_on_is_asked_before_each_try() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ours = to_change(&file(&dir, "a"));
        for said in 0..3 {
            let (mut asked, mut tries) = (0, 0);
            let still = || {
                asked += 1;
                asked <= said
            };
            let done = change_while(&ours, still, Deadline::one_ask(), || {
                tries += 1;
                cancelled::<()>()
            });
            assert_eq!(done.expect("nobody has it").is_some(), said == 2);
            assert_eq!(tries, said);
        }
    }

    /// A pass that meets many files in use has an end, whatever each of them
    /// has at least. What nobody has is changed in it all the same, a folder
    /// too: the next pass would meet the same files first again.
    #[test]
    fn a_pass_over_many_files_in_use_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths: Vec<_> = (0..60).map(|i| file(&dir, &i.to_string())).collect();
        let holders: Vec<_> = paths.iter().map(|p| Holder::of(p, Kind::Rh)).collect();
        let ours: Vec<File> = paths.iter().map(|p| to_change(p)).collect();
        let last = to_change(&file(&dir, "last"));
        let below = dir.path().join("folder");
        std::fs::create_dir(&below).expect("make the folder");
        let folder = {
            let until = Deadline::after(AT_ONCE);
            open(&below, DELETE | SYNCHRONIZE, EVERYTHING, 0, until).expect("opens")
        };
        let done = within(Duration::from_secs(20), move || {
            let until = Deadline::one_ask();
            let changed =
                |file: &File| change(file, until, || delete(file)).map(|done| done.is_ok());
            let held = ours
                .iter()
                .filter(|file| changed(file) == Err(Held))
                .count();
            (held, changed(&last), changed(&folder))
        });
        assert_eq!(done, Some((60, Ok(true), Ok(true))));
        let asked = holders.iter().filter(|h| h.was_asked()).count();
        let most = CHANGES_HAVE.as_millis() / CHANGE_HAS.as_millis() + 1;
        assert!(asked as u128 <= most, "{asked} asked");
        drop(holders);
        assert!(paths.iter().all(|path| path.exists()));
    }

    /// Once a change is over, its handle is its owner's again: what that does
    /// with it next is not cancelled.
    #[test]
    fn nothing_is_cancelled_after_the_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir, "a");
        let holder = Holder::of(&path, Kind::Rh);
        let done = change(holder.file(), Deadline::one_ask(), || {
            std::thread::sleep(CHANGE_HAS / 2);
            std::io::Result::Ok(())
        });
        assert!(done.expect("nothing was asked").is_ok());
        std::thread::sleep(CHANGE_HAS * 4);
        assert!(!holder.has_ended(), "its request is still under way");
        // The control: during a change it is.
        let done = change(holder.file(), Deadline::one_ask(), || {
            std::thread::sleep(CHANGE_HAS * 4);
            std::io::Result::Ok(())
        });
        assert!(done.expect("nothing was asked").is_ok());
        assert!(holder.has_ended());
    }

    /// Nothing is changed while the thread that ends a change does not run, and
    /// one that could not be started is started by the next change.
    #[test]
    fn nothing_is_changed_without_the_thread_that_ends_it() {
        static ONE: Canceller = Canceller::new();
        let starts = AtomicUsize::new(0);
        let start = |ok: bool| {
            starts.fetch_add(1, SeqCst);
            if ok {
                Ok(std::thread::spawn(|| ()))
            } else {
                Err(std::io::ErrorKind::WouldBlock.into())
            }
        };
        let is_up = |ok: bool| ONE.up(|| start(ok)).is_some();
        assert!(!is_up(false));
        assert!(!is_up(true), "started, and it does not come up");
        assert!(!is_up(true));
        assert_eq!(starts.load(SeqCst), 2, "started once");
        std::thread::spawn(|| ONE.run());
        assert!(is_up(true));
        assert_eq!(starts.load(SeqCst), 2);

        static NONE: Canceller = Canceller::new();
        lock(&NONE.list).started = true;
        let dir = tempfile::tempdir().expect("tempdir");
        let ours = to_change(&file(&dir, "a"));
        assert!(NONE.watch(&ours, CHANGE_HAS).is_err());
    }

    /// The thread is gone when [`Canceller::end`] comes back, long before the limit it
    /// was asleep for, and the next change has one again. One that is still needed stays.
    #[test]
    fn the_thread_that_ends_a_change_can_be_ended_itself() {
        static ONE: Canceller = Canceller::new();
        const LONG: Duration = Duration::from_secs(600);
        let dir = tempfile::tempdir().expect("tempdir");
        let ours = to_change(&file(&dir, "a"));
        let is_there = || lock(&ONE.list).up;
        let ends = || within(AT_ONCE, || ONE.end()).expect("it waits for the limit");
        ends();
        for _ in 0..3 {
            let under_way = ONE.watch(&ours, LONG).expect("the thread runs");
            // Asleep until the limit: as after a change that was made at once.
            while lock(&ONE.list).looks_at.is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(under_way);
            assert!(is_there());
            ends();
            assert!(!is_there());
        }

        let under_way = ONE.watch(&ours, CHANGE_HAS * 4).expect("the thread runs");
        let end = std::thread::spawn(|| ONE.end());
        std::thread::sleep(CHANGE_HAS);
        assert!(is_there() && !end.is_finished(), "a change is under way");
        drop(under_way);
        end.join().expect("it ends");
        assert!(!is_there());
    }
}
