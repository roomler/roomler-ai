// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Opens of a file that never wait for another program that has it open.
//! Windows only.
//!
//! `NtCreateFile` with `FILE_COMPLETE_IF_OPLOCKED` answers at once, and the
//! caller decides.
//!
//! | Call | Does |
//! |---|---|
//! | [`open_to_read`], [`read_to_string`] | the open asked again every 10 ms until its [`Deadline`]: a program that lets go by then changes nothing. After it, the error [`is_held`] knows |
//! | [`keep`], [`keep_program_of`] | the same open, made twice, of a file that Windows opens for us next: a program to start, a file to copy or to map. Both stay open across that call |
//! | the opens of `machine_tree` in `crates/agent-core` | the same way of asking, for an entry opened as itself or below a held folder ([`open_itself`], [`ask`], [`again`]) |
//!
//! ⚠️ "Held" says nothing about the file but that another program has it. It is
//! never "not there", never "not ours" and never "checked": each caller decides
//! what it does without the file.
//!
//! ⚠️ One [`Deadline`] covers one pass, not one call, so that ten held files
//! cost what one does.
//!
//! ⚠️ [`keep`] makes two opens and needs both, each an open of its own, never
//! one handle duplicated. `nobody_takes_a_kept_file` measures it for every kind
//! of oplock.

#![cfg(windows)]

use std::fs::File;
use std::io::Read as _;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{FromRawHandle as _, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_COMPLETE_IF_OPLOCKED, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT,
    FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    HANDLE, NTSTATUS, RtlNtStatusToDosError, STATUS_OPLOCK_BREAK_IN_PROGRESS,
    STATUS_SHARING_VIOLATION, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_EXECUTE, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

/// The step between two asks for a held file.
const ASK_AGAIN: Duration = Duration::from_millis(10);

/// What Windows says of a file that another program has open and does not share
/// as we ask for it.
const ERROR_SHARING_VIOLATION: i32 = 32;

const OBJ_CASE_INSENSITIVE: u32 = 0x40;

const EVERYTHING: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// How long the start of a program asks for its file, on a thread that has
/// other things to do.
pub const START_WAIT: Duration = Duration::from_millis(250);

/// Until when a pass asks again for a file that another program has open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline(Instant);

impl Deadline {
    /// Each file is asked for once: for a caller with an answer to give without
    /// it.
    pub fn one_ask() -> Self {
        Self(Instant::now())
    }

    /// `limit` from now.
    pub fn after(limit: Duration) -> Self {
        Self(Instant::now() + limit)
    }

    /// [`START_WAIT`] from now: for the start of one program.
    pub fn for_a_start() -> Self {
        Self::after(START_WAIT)
    }

    fn passed(self) -> bool {
        Instant::now() >= self.0
    }
}

/// Another program has the file open and has not let go of it by the
/// [`Deadline`]. [`is_held`] is the question to ask of an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held;

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another program has it open and has not let go of it")
    }
}

impl std::error::Error for Held {}

impl From<Held> for std::io::Error {
    fn from(held: Held) -> Self {
        Self::new(std::io::ErrorKind::ResourceBusy, held)
    }
}

/// Whether `e` says that another program has the file: [`Held`], or a sharing
/// violation, which is the answer where that program shares nothing. The two
/// are one answer here. By the error itself, or what it comes from, not by its
/// kind: Windows' own `ERROR_BUSY` has the kind of [`Held`] and means something
/// else.
pub fn is_held(e: &std::io::Error) -> bool {
    let inner = e.get_ref().map(|inner| inner as &dyn std::error::Error);
    e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
        || std::iter::successors(inner, |cause| cause.source()).any(|cause| cause.is::<Held>())
}

/// [`is_held`] of an error that has had words put before it: whether that is
/// what it comes from.
#[cfg(any(test, feature = "anyhow"))]
pub fn comes_from_held(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause.is::<Held>() || cause.downcast_ref::<std::io::Error>().is_some_and(is_held)
    })
}

/// A file that this process has open, twice, across the call that needs it. No
/// child gets it.
#[derive(Debug)]
#[must_use = "the file is kept only while this is"]
pub struct Kept {
    /// `None`: it could not be opened, for a reason other than a hold.
    #[allow(dead_code)] // Open is all they have to be.
    files: Option<[File; 2]>,
}

/// The call that a file is kept for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// To start it, or to load it as data.
    Start,
    /// To copy from it.
    Copy,
}

impl Use {
    /// What our opens share: what the call's own open does. It goes through
    /// beside whom it goes through without us, and an update can move the file
    /// away and delete it meanwhile, as it can during the call. A start that
    /// meets a program writing to the file fails with a sharing violation, and
    /// a copy goes on (both measured).
    fn shares(self) -> u32 {
        match self {
            Self::Start => FILE_SHARE_READ | FILE_SHARE_DELETE,
            Self::Copy => EVERYTHING,
        }
    }
}

/// `path`, opened before Windows opens it for us, for `call`. Let go of it
/// right after that call, whatever came of it, and before anything waits for
/// what was started.
///
/// An error only where another program has the file past `until`
/// ([`is_held`]): the call is not to be made then. A file that cannot be
/// opened for any other reason (no access, not there, a file system that does
/// not know the way we ask) is not kept, and the call goes on and answers as
/// it always has. That is said once for a file and a reason.
///
/// ⚠️ It answers for this one file.
pub fn keep(path: &Path, call: Use, until: Deadline) -> std::io::Result<Kept> {
    keep_with(path, call, until, || ())
}

/// [`keep`], with `between` called between its two opens: a test's place for
/// another program that comes just then.
fn keep_with(
    path: &Path,
    call: Use,
    until: Deadline,
    between: impl FnOnce(),
) -> std::io::Result<Kept> {
    const AS_A_START_OPENS_IT: u32 =
        FILE_READ_DATA | FILE_EXECUTE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let one = || {
        open(
            path,
            AS_A_START_OPENS_IT,
            call.shares(),
            FILE_NON_DIRECTORY_FILE,
            until,
        )
    };
    let both = one().and_then(|first| {
        between();
        Ok([first, one()?])
    });
    match both {
        Ok(files) => Ok(Kept { files: Some(files) }),
        Err(e) if is_held(&e) => Err(e),
        Err(e) => {
            if first_time(path, e.raw_os_error()) {
                #[cfg(any(test, feature = "tracing"))]
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "the file could not be opened ahead of its use, which goes on without that"
                );
            }
            Ok(Kept { files: None })
        }
    }
}

/// Whether [`keep`] has not said `code` of `path` yet. A process keeps a few
/// programs, so past 64 of them something else is wrong, and it is said again.
fn first_time(path: &Path, code: Option<i32>) -> bool {
    static SAID: Mutex<Vec<(PathBuf, Option<i32>)>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    if said.iter().any(|(p, c)| p == path && *c == code) {
        return false;
    }
    if said.len() >= 64 {
        said.clear();
    }
    said.push((path.to_path_buf(), code));
    true
}

/// [`keep`] for the program a command line starts, where that names it by a
/// full path. Otherwise the line names no file.
pub fn keep_program_of(command_line: &str, until: Deadline) -> std::io::Result<Kept> {
    match program_of(command_line) {
        Some(program) => keep(program, Use::Start, until),
        None => Ok(Kept { files: None }),
    }
}

/// The program `command_line` begins with, in quotes or up to the first
/// blank, when it is a full path.
fn program_of(command_line: &str) -> Option<&Path> {
    let line = command_line.trim_start();
    let program = match line.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next(),
        None => line.split([' ', '\t']).next(),
    };
    program.map(Path::new).filter(|p| p.is_absolute())
}

/// `File::open`, without a wait for another program past `until`.
pub fn open_to_read(path: &Path, until: Deadline) -> std::io::Result<File> {
    open(
        path,
        FILE_GENERIC_READ,
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE,
        until,
    )
}

/// The entry at `path` itself, a file, a folder or a link, never what a link
/// leads to, opened with `access` and its attributes and with backup intent (as
/// `FILE_FLAG_OPEN_REPARSE_POINT` and `FILE_FLAG_BACKUP_SEMANTICS` open it),
/// without a wait for another program past `until`.
pub fn open_itself(path: &Path, access: u32, until: Deadline) -> std::io::Result<File> {
    const ITSELF: u32 = FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT;
    open(
        path,
        access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        EVERYTHING,
        ITSELF,
        until,
    )
}

/// `std::fs::read_to_string`, without a wait for another program past `until`.
pub fn read_to_string(path: &Path, until: Deadline) -> std::io::Result<String> {
    let mut text = String::new();
    open_to_read(path, until)?.read_to_string(&mut text)?;
    Ok(text)
}

/// The entry at `path` opened with `access` (`SYNCHRONIZE` in it) and
/// `options`, sharing `shares`, as `CreateFileW` opens it: with
/// `FILE_NON_DIRECTORY_FILE` alone a link is followed, and a folder is refused
/// access. The handle is not inheritable.
fn open(
    path: &Path,
    access: u32,
    shares: u32,
    options: u32,
    until: Deadline,
) -> std::io::Result<File> {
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
    let (status, handle, _) = ask(until, |handle, io| {
        // SAFETY: `what` points at `name`, and `name` into its buffer: all
        // outlive the call, which writes to `handle` and `io` alone.
        unsafe {
            NtCreateFile(
                handle,
                access,
                &what,
                io,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                shares,
                FILE_OPEN,
                options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_COMPLETE_IF_OPLOCKED,
                std::ptr::null(),
                0,
            )
        }
    })?;
    if status < 0 {
        // SAFETY: a number in, a number out.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(std::io::Error::from_raw_os_error(code as i32));
    }
    // SAFETY: the handle the call just gave this process; the `File` closes
    // it, once.
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

/// `attempt`, an `NtCreateFile` with `FILE_COMPLETE_IF_OPLOCKED`, again until
/// it answers something other than "another program has it": that answer's
/// status, handle and `Information`. What it still says at `until` otherwise:
/// [`Held`], or the sharing violation as it is. At least one ask is made.
pub fn ask(
    until: Deadline,
    mut attempt: impl FnMut(&mut HANDLE, &mut IO_STATUS_BLOCK) -> NTSTATUS,
) -> Result<(NTSTATUS, HANDLE, usize), Held> {
    loop {
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: a plain-data struct the call fills in; zeroes are valid.
        let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let status = attempt(&mut handle, &mut io);
        let answer = Ok((status, handle, io.Information));
        match status {
            STATUS_OPLOCK_BREAK_IN_PROGRESS => {
                // ⚠️ A success code, and no answer: the handle goes, and it is
                // asked again.
                if !handle.is_null() {
                    // SAFETY: the handle the attempt just gave; closed once.
                    drop(unsafe { File::from_raw_handle(handle as RawHandle) });
                }
                if until.passed() {
                    return Err(Held);
                }
            }
            STATUS_SHARING_VIOLATION if !until.passed() => {}
            _ => return answer,
        }
        std::thread::sleep(ASK_AGAIN);
    }
}

/// `act` again while `held` says of its answer that another program has what it
/// opens, until `until`: for an open that is to end before the next is made.
pub fn again<T>(until: Deadline, held: impl Fn(&T) -> bool, mut act: impl FnMut() -> T) -> T {
    loop {
        let answer = act();
        if !held(&answer) || until.passed() {
            return answer;
        }
        std::thread::sleep(ASK_AGAIN);
    }
}

/// The full path `path` as `NtCreateFile` takes it.
fn nt_name(path: &Path) -> Vec<u16> {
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

/// For the tests of this crate and of those that use it: another program that
/// has a file open, and a limit for what must not wait for it.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_support {
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
    };

    /// How a [`Holder`] has the file (`FSCTL_REQUEST_*OPLOCK*`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Level1,
        Level2,
        Batch,
        Filter,
        /// Read caching.
        R,
        /// Read and handle caching.
        Rh,
        /// Read and write caching.
        Rw,
        /// Read, write and handle caching.
        Rwh,
    }

    impl Kind {
        /// One of each that behaves in a way of its own.
        pub const ALL: [Self; 4] = [Self::Batch, Self::Filter, Self::Rh, Self::Rwh];

        /// Every one that Windows has.
        pub const EVERY: [Self; 8] = [
            Self::Level1,
            Self::Level2,
            Self::Batch,
            Self::Filter,
            Self::R,
            Self::Rh,
            Self::Rw,
            Self::Rwh,
        ];

        /// The kinds that are a hold for an open to read, a start and a copy.
        pub const STOP_A_READ: [Self; 2] = [Self::Batch, Self::Rwh];

        /// The control code, and the level `FSCTL_REQUEST_OPLOCK` asks for.
        fn request(self) -> (u32, u32) {
            match self {
                Self::Level1 => (0x9_0000, 0),
                Self::Level2 => (0x9_0004, 0),
                Self::Batch => (0x9_0008, 0),
                Self::Filter => (0x9_005C, 0),
                Self::R => (0x9_0240, 1),
                Self::Rh => (0x9_0240, 3),
                Self::Rw => (0x9_0240, 5),
                Self::Rwh => (0x9_0240, 7),
            }
        }
    }

    /// `GENERIC_READ`: what a [`Holder`] has the file open for where nothing
    /// is said.
    const TO_READ: u32 = 0x8000_0000;

    /// Another program that has a file open, until it is dropped.
    pub struct Holder {
        file: File,
        asked: Box<OVERLAPPED>,
        _request: Box<[u32; 3]>,
        _answer: Box<[u32; 6]>,
    }

    // SAFETY: the pointer in `asked` is null, and the boxes stay where they
    // are when the holder moves to another thread.
    unsafe impl Send for Holder {}

    impl Holder {
        /// Holds `path`, sharing everything.
        pub fn of(path: &Path, kind: Kind) -> Self {
            Self::sharing(path, kind, 7)
        }

        /// Holds `path` with the share mode `share`. A file written a moment
        /// ago may be open in a scanner, and is held once that is done.
        pub fn sharing(path: &Path, kind: Kind, share: u32) -> Self {
            let end = Instant::now() + Duration::from_secs(20);
            loop {
                match Self::with(path, kind, TO_READ, share) {
                    Ok(holder) => return holder,
                    Err(e) => assert!(Instant::now() < end, "{}: {e}", path.display()),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Holds `path`, or what Windows says when it cannot be held now.
        pub fn try_of(path: &Path, kind: Kind) -> std::io::Result<Self> {
            Self::with(path, kind, TO_READ, 7)
        }

        /// [`Self::try_of`] with the file open for `access` and the share mode
        /// `share`.
        pub fn with(path: &Path, kind: Kind, access: u32, share: u32) -> std::io::Result<Self> {
            let file = std::fs::OpenOptions::new()
                .access_mode(access)
                .share_mode(share)
                // The second lets it be a folder.
                .custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?;
            // SAFETY: a plain-data struct; zeroes are valid.
            let mut asked: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
            let (code, level) = kind.request();
            // REQUEST_OPLOCK_INPUT_BUFFER: version 1, 12 bytes; the level; a request.
            let request = Box::new([1 | (12 << 16), level, 1u32]);
            let mut answer = Box::new([0u32; 6]);
            let (input, input_len, output, output_len) = if level == 0 {
                (std::ptr::null(), 0, std::ptr::null_mut(), 0)
            } else {
                (
                    request.as_ptr().cast(),
                    12,
                    answer.as_mut_ptr().cast(),
                    std::mem::size_of_val(&*answer) as u32,
                )
            };
            // SAFETY: a live handle opened for overlapped I/O; the buffers and
            // `asked` are boxes that the holder keeps until the request ended.
            let done = unsafe {
                DeviceIoControl(
                    file.as_raw_handle() as HANDLE,
                    code,
                    input,
                    input_len,
                    output,
                    output_len,
                    std::ptr::null_mut(),
                    &mut *asked,
                )
            };
            let e = std::io::Error::last_os_error();
            if done == 0 && e.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
                return Ok(Self {
                    file,
                    asked,
                    _request: request,
                    _answer: answer,
                });
            }
            Err(e)
        }

        /// Whether it has been asked to let go.
        pub fn was_asked(&self) -> bool {
            self.ended(false)
        }

        /// Lets go `after` it has been asked, on a thread of its own.
        pub fn lets_go(self, after: Duration) -> std::thread::JoinHandle<()> {
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(20);
                while !self.was_asked() && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::thread::sleep(after);
            })
        }

        fn ended(&self, wait: bool) -> bool {
            let mut bytes = 0;
            // SAFETY: the handle and the request it belongs to, both alive.
            unsafe {
                GetOverlappedResult(
                    self.file.as_raw_handle() as HANDLE,
                    &*self.asked,
                    &mut bytes,
                    i32::from(wait),
                ) != 0
            }
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            // The request writes to the boxes, so it ends before they go.
            // SAFETY: the handle and the request it belongs to, both alive.
            unsafe { CancelIoEx(self.file.as_raw_handle() as HANDLE, &*self.asked) };
            self.ended(true);
        }
    }

    /// What `act` answers when it does within `limit`, on a thread of its own;
    /// `None` when it still waits then.
    pub fn within<T: Send + 'static>(
        limit: Duration,
        act: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(act());
        });
        rx.recv_timeout(limit).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Holder, Kind, within};
    use super::*;
    use std::os::windows::io::AsRawHandle as _;

    /// What a call that must not wait may take on a busy runner.
    const AT_ONCE: Duration = Duration::from_secs(3);

    fn file(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "0.4.1\n").expect("write the file");
        path
    }

    #[test]
    fn a_file_nobody_has_reads_as_before() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir);
        let read = read_to_string(&path, Deadline::one_ask()).expect("reads");
        assert_eq!(read, "0.4.1\n");
        let verbatim = std::fs::canonicalize(&path).expect("canonicalize");
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
        assert!(read_to_string(&verbatim, Deadline::one_ask()).is_ok());
    }

    /// The error of a file that cannot be opened is the one `File::open` gives.
    #[test]
    fn every_other_error_is_the_one_the_plain_open_gives() {
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [
            dir.path().join("missing.txt"),
            dir.path().join("missing").join("file.txt"),
            dir.path().to_path_buf(),
        ] {
            let plain = File::open(&path).expect_err("no file there");
            let ours = open_to_read(&path, Deadline::one_ask()).expect_err("no file there");
            assert_eq!(ours.raw_os_error(), plain.raw_os_error(), "{path:?}");
            assert!(!is_held(&ours), "{path:?}");
        }
        // ERROR_BUSY has the kind of a held file and is none.
        assert!(!is_held(&std::io::Error::from_raw_os_error(170)));
        assert!(is_held(&Held.into()) && is_held(&std::io::Error::from_raw_os_error(32)));
    }

    #[test]
    fn a_held_file_is_said_to_be_held_and_never_waited_for() {
        for kind in Kind::STOP_A_READ {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = file(&dir);
            let holder = Holder::of(&path, kind);
            for limit in [Duration::ZERO, Duration::from_millis(250)] {
                let path = path.clone();
                let read = within(limit + AT_ONCE, move || {
                    read_to_string(&path, Deadline::after(limit))
                });
                let e = read
                    .unwrap_or_else(|| panic!("{kind:?}: waited for the holder"))
                    .expect_err("it is held");
                assert!(is_held(&e), "{kind:?}: {e}");
                assert_eq!(e.kind(), std::io::ErrorKind::ResourceBusy);
            }
            drop(holder);
            assert!(read_to_string(&path, Deadline::after(AT_ONCE)).is_ok());
        }
    }

    /// The two kinds that are no hold for an open to read.
    #[test]
    fn a_holder_that_lets_everybody_read_is_no_hold() {
        for kind in [Kind::Filter, Kind::Rh] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = file(&dir);
            let _holder = Holder::of(&path, kind);
            let read = within(AT_ONCE, move || read_to_string(&path, Deadline::one_ask()));
            assert_eq!(read.expect("no wait").expect("reads"), "0.4.1\n");
        }
    }

    /// A program that lets go in time is no hold, one that shares nothing
    /// neither, for which the answer meanwhile is a sharing violation (of the
    /// two kinds, only the first hears of us then: measured).
    #[test]
    fn a_holder_that_lets_go_when_asked_is_outwaited() {
        for (kind, share) in [(Kind::Batch, 7), (Kind::Rwh, 7), (Kind::Batch, 0)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = file(&dir);
            let gone = Holder::sharing(&path, kind, share).lets_go(Duration::from_millis(100));
            let read = within(Duration::from_secs(10), move || {
                read_to_string(&path, Deadline::after(Duration::from_secs(8)))
            });
            let read = read.unwrap_or_else(|| panic!("{kind:?}, share {share}: no answer"));
            assert_eq!(read.expect("let go"), "0.4.1\n", "{kind:?}, share {share}");
            gone.join().expect("the holder");
        }
    }

    /// One that shares nothing and stays is a hold as well.
    #[test]
    fn a_holder_that_shares_nothing_and_stays_is_a_hold() {
        for kind in Kind::STOP_A_READ {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = file(&dir);
            let _holder = Holder::sharing(&path, kind, 0);
            let read = within(AT_ONCE, move || {
                read_to_string(&path, Deadline::after(Duration::from_millis(50)))
            });
            let e = read.expect("no wait").expect_err("it is held");
            assert!(is_held(&e), "{kind:?}: {e}");
        }
    }

    /// The handle stays in this process: a child started with handle
    /// inheritance does not get it.
    #[test]
    fn the_handle_is_not_inheritable() {
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
        let dir = tempfile::tempdir().expect("tempdir");
        let open = open_to_read(&file(&dir), Deadline::one_ask()).expect("opens");
        let mut flags = 0;
        // SAFETY: a live handle, and a u32 the call fills in.
        let ok = unsafe { GetHandleInformation(open.as_raw_handle() as HANDLE, &mut flags) };
        assert_ne!(ok, 0);
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
    }

    /// A held file is not kept, and that is the error.
    #[test]
    fn a_held_file_is_not_kept() {
        for kind in Kind::ALL {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = file(&dir);
            let holder = Holder::of(&path, kind);
            let ask = path.clone();
            let limit = Duration::from_millis(100);
            let kept = within(limit + AT_ONCE, move || {
                keep(&ask, Use::Start, Deadline::after(limit))
            });
            let kept = kept.unwrap_or_else(|| panic!("{kind:?}: waited for the holder"));
            if Kind::STOP_A_READ.contains(&kind) {
                let e = kept.expect_err("it is held");
                assert!(is_held(&e), "{kind:?}: {e}");
                let e = anyhow::Error::new(e).context("not started");
                assert!(comes_from_held(&e), "{kind:?}: {e:#}");
                drop(holder);
                let free = keep(&path, Use::Start, Deadline::after(AT_ONCE));
                assert!(free.is_ok(), "{kind:?}");
            } else {
                assert!(kept.expect("no hold").files.is_some(), "{kind:?}");
            }
        }
        assert!(!comes_from_held(&anyhow::anyhow!("(os error 32)")));
    }

    /// What another program has the file open for: its attributes,
    /// `SYNCHRONIZE`, `READ_CONTROL`, to read, to run.
    const ACCESSES: [u32; 5] = [0x80, 0x10_0000, 0x2_0080, 0x8000_0000, 0xa0];

    /// A program of Windows, copied to where a test may keep it.
    fn program(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("program.exe");
        std::fs::copy(r"C:\Windows\System32\where.exe", &path).expect("copy a program");
        path
    }

    /// `path` started, or copied, by its name; what it answered.
    fn used(path: &Path, call: Use) -> std::io::Result<()> {
        use std::process::{Command, Stdio};
        match call {
            Use::Start => {
                let mut quiet = Command::new(path);
                quiet.arg("/?").stdin(Stdio::null());
                quiet.stdout(Stdio::null()).stderr(Stdio::null());
                quiet.spawn()?.wait()?;
            }
            Use::Copy => {
                std::fs::copy(path, path.with_extension("copy"))?;
            }
        }
        // And an open to read, which is what each of them begins with.
        File::open(path).map(drop)
    }

    /// What [`used`] answers; `None` when `holder` heard of it and it has not
    /// ended [`AT_ONCE`] later. A busy runner may take longer than that for a
    /// start that meets nobody.
    fn used_beside(path: &Path, call: Use, holder: Option<&Holder>) -> Option<std::io::Result<()>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let at = path.to_path_buf();
        std::thread::spawn(move || tx.send(used(&at, call)));
        let (began, mut asked) = (Instant::now(), None);
        while began.elapsed() < Duration::from_secs(60) {
            if let Ok(answer) = rx.recv_timeout(Duration::from_millis(20)) {
                return Some(answer);
            }
            if holder.is_some_and(Holder::was_asked) {
                let since = asked.get_or_insert_with(Instant::now);
                if since.elapsed() > AT_ONCE {
                    return None;
                }
            }
        }
        None
    }

    /// Every kind of oplock and every access, of a program that was there
    /// before the file is kept and of one that comes after: the file is held,
    /// or its use goes through at once. That takes both opens.
    #[test]
    fn nobody_takes_a_kept_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = program(&dir);
        drop(Holder::of(&path, Kind::Batch));
        let (mut waited, mut held, mut went) = (Vec::new(), 0, 0);
        for call in [Use::Start, Use::Copy] {
            for kind in Kind::EVERY {
                for access in ACCESSES {
                    for comes_first in [true, false] {
                        let take = || Holder::with(&path, kind, access, 7).ok();
                        let mut holder = comes_first.then(take).flatten();
                        let at = path.clone();
                        let asked = Duration::from_millis(if comes_first { 0 } else { 2000 });
                        let kept = within(AT_ONCE, move || keep(&at, call, Deadline::after(asked)));
                        let cell = format!("{call:?}, {kind:?} with {access:#x}, {comes_first}");
                        let kept = match kept.unwrap_or_else(|| panic!("{cell}: keep waited")) {
                            Ok(kept) => kept,
                            Err(e) => {
                                assert!(comes_first && is_held(&e), "{cell}: {e}");
                                held += 1;
                                continue;
                            }
                        };
                        if !comes_first {
                            holder = take();
                        }
                        match used_beside(&path, call, holder.as_ref()) {
                            Some(answer) => {
                                assert!(answer.is_ok(), "{cell}: {answer:?}");
                                went += 1;
                            }
                            // Goes on once the holder is dropped.
                            None => waited.push(cell),
                        }
                        drop((holder, kept));
                    }
                }
            }
        }
        assert!(waited.is_empty(), "waited: {waited:#?}");
        // Five accesses, two calls: level 1, batch, RW and RWH were there first.
        assert_eq!((held, went), (40, 120));
    }

    /// Another program that comes between the two opens: the second says that
    /// the file is held, and neither is left open. One that lets go when it is
    /// asked is outwaited there too.
    #[test]
    fn a_program_that_comes_between_the_two_opens_holds_the_file() {
        const ATTRIBUTES: u32 = 0x80;
        for kind in [Kind::Rw, Kind::Rwh] {
            for lets_go in [false, true] {
                let dir = tempfile::tempdir().expect("tempdir");
                let path = file(&dir);
                drop(Holder::of(&path, Kind::Batch));
                let limit = Duration::from_millis(if lets_go { 8000 } else { 100 });
                let at = path.clone();
                let answer = within(limit + AT_ONCE, move || {
                    let mut theirs = None;
                    let kept = keep_with(&at, Use::Start, Deadline::after(limit), || {
                        let holder = Holder::with(&at, kind, ATTRIBUTES, 7).expect("one is there");
                        if lets_go {
                            drop(holder.lets_go(Duration::from_millis(50)));
                        } else {
                            theirs = Some(holder);
                        }
                    });
                    (kept, theirs)
                });
                let (kept, theirs) = answer.unwrap_or_else(|| panic!("{kind:?}: waited"));
                if lets_go {
                    assert!(kept.expect("let go").files.is_some(), "{kind:?}");
                    continue;
                }
                let e = kept.expect_err("it is held");
                assert!(is_held(&e), "{kind:?}: {e}");
                drop(theirs);
                // Batch is refused while anybody else has the file open.
                assert!(Holder::try_of(&path, Kind::Batch).is_ok(), "{kind:?}");
            }
        }
    }

    /// A lock on a part of the file, and a program that only wants to hear of
    /// writers, are no hold. A lock that comes and goes while the file is kept
    /// changes nothing.
    #[test]
    fn a_lock_or_a_filter_makes_no_hold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = program(&dir);
        drop(Holder::of(&path, Kind::Batch));
        let start = |what: &str, holder: Option<&Holder>| {
            let went = used_beside(&path, Use::Start, holder);
            assert!(went.unwrap_or_else(|| panic!("{what}: waited")).is_ok());
        };
        let filter = Holder::of(&path, Kind::Filter);
        let kept = keep(&path, Use::Start, Deadline::one_ask());
        assert!(kept.expect("a filter").files.is_some());
        start("a filter", Some(&filter));
        drop(filter);
        let locked = File::open(&path).expect("opens");
        locked.lock().expect("locks");
        let kept = keep(&path, Use::Start, Deadline::one_ask()).expect("a lock");
        assert!(kept.files.is_some());
        start("a lock", None);
        drop(locked);
        assert!(Holder::with(&path, Kind::Rwh, 0x80, 7).is_err());
        start("a lock that is gone", None);
    }

    /// The file of a program that runs is kept, by two at once, and started
    /// again; let go of, it can be moved away while its child runs.
    #[test]
    fn a_running_program_is_kept_and_started_again() {
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("program.exe");
        std::fs::copy(r"C:\Windows\System32\ping.exe", &path).expect("copy a program");
        let run = || {
            let mut stays = Command::new(&path);
            stays.args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null());
            stays.spawn()
        };
        // Written a moment ago.
        let kept = keep(&path, Use::Start, Deadline::after(AT_ONCE)).expect("nobody has it");
        let mut first = run().expect("starts");
        let again = keep(&path, Use::Start, Deadline::one_ask()).expect("it runs, and is kept");
        assert!(again.files.is_some());
        let second = run();
        drop((kept, again));
        let aside = std::fs::rename(&path, dir.path().join("aside.exe"));
        let lives = first.try_wait().expect("asks").is_none();
        let started = second.as_ref().map(|_| ()).map_err(ToString::to_string);
        for mut child in std::iter::once(first).chain(second) {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(lives, "the first ran all the while");
        assert_eq!(started, Ok(()), "a second one");
        assert!(aside.is_ok(), "{aside:?}");
    }

    /// A start beside a program that writes the file fails with a sharing
    /// violation, and so it is held. A copy goes on beside one, and so does a
    /// start beside a program that may delete the file.
    #[test]
    fn a_kept_file_shares_what_the_call_shares() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const WRITES: u32 = 0x4000_0000;
        const DELETES: u32 = 0x1_0000;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = program(&dir);
        drop(Holder::of(&path, Kind::Batch));
        for (access, call, goes) in [
            (WRITES, Use::Start, false),
            (WRITES, Use::Copy, true),
            (DELETES, Use::Start, true),
            (DELETES, Use::Copy, true),
        ] {
            let cell = format!("{access:#x}, {call:?}");
            let mut there = std::fs::OpenOptions::new();
            let there = there.access_mode(access).share_mode(7).open(&path);
            let there = there.expect("opens");
            let bare = used(&path, call);
            assert_eq!(bare.is_ok(), goes, "{cell}: {bare:?}");
            match keep(&path, call, Deadline::one_ask()) {
                Ok(kept) => assert!(goes && kept.files.is_some(), "{cell}"),
                Err(e) => assert!(!goes && is_held(&e), "{cell}: {e}"),
            }
            drop(there);
        }
        // One that comes to write while a start's file is kept does not get it.
        let kept = keep(&path, Use::Start, Deadline::one_ask()).expect("free");
        for kind in Kind::EVERY {
            let e = Holder::with(&path, kind, WRITES, 7).map(drop).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(ERROR_SHARING_VIOLATION), "{kind:?}");
        }
        drop(kept);
    }

    /// While a file is kept, nobody else takes it. A child started meanwhile,
    /// with handle inheritance, does not have it: with the child still running,
    /// the file is anybody's again as soon as it is let go of here. It is in no
    /// update's way.
    #[test]
    fn a_kept_file_cannot_be_taken_and_no_child_gets_it() {
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir);
        drop(Holder::of(&path, Kind::Batch));
        let kept = keep(&path, Use::Start, Deadline::for_a_start()).expect("nobody has it");
        for kind in Kind::STOP_A_READ {
            assert!(Holder::try_of(&path, kind).is_err(), "{kind:?}");
        }
        // Kept, it can be moved away and replaced, as an update does.
        let aside = dir.path().join("aside");
        std::fs::rename(&path, &aside).expect("moved away");
        std::fs::rename(&aside, &path).expect("and back");
        // Piped, so that std starts it with handle inheritance.
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("ping starts");
        drop(kept);
        let taken = Holder::try_of(&path, Kind::Batch);
        let lives = child.try_wait().expect("asks").is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(lives, "the child was there to have it");
        assert!(taken.is_ok(), "somebody still has it open");
    }

    /// A file that cannot be opened for another reason is no hold: the call it
    /// was opened for goes on, and that is said once.
    #[test]
    fn a_file_that_cannot_be_opened_ahead_holds_nothing_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        for path in [dir.path().join("missing.exe"), dir.path().to_path_buf()] {
            let kept = keep(&path, Use::Start, Deadline::one_ask()).expect("no hold");
            assert!(kept.files.is_none(), "{path:?}");
            assert!(!first_time(
                &path,
                open_to_read(&path, Deadline::one_ask())
                    .unwrap_err()
                    .raw_os_error()
            ));
        }
        let said = dir.path().join("said.exe");
        assert!(first_time(&said, Some(5)) && !first_time(&said, Some(5)));
        assert!(first_time(&said, Some(3)), "another reason is said");
    }

    #[test]
    fn a_command_line_names_its_program_by_a_full_path_or_not_at_all() {
        for (line, program) in [
            (
                r#""C:\Program Files\a.exe" run"#,
                Some(r"C:\Program Files\a.exe"),
            ),
            (r#"  "C:\a.exe""#, Some(r"C:\a.exe")),
            (r"C:\a.exe -n 1", Some(r"C:\a.exe")),
            (r#""cmd" /c "C:\a.exe""#, None),
            ("powershell -NoProfile", None),
            ("", None),
        ] {
            assert_eq!(program_of(line), program.map(Path::new), "{line:?}");
        }
        let until = Deadline::one_ask();
        assert!(
            keep_program_of("cmd /c rem", until)
                .expect("goes on")
                .files
                .is_none()
        );
    }

    /// An error that comes from a held file is one, however it is wrapped.
    #[test]
    fn an_error_that_comes_from_a_held_file_is_held() {
        use std::io::{Error, ErrorKind};
        #[derive(Debug)]
        struct Of(Held);
        impl std::fmt::Display for Of {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("the folder says")
            }
        }
        impl std::error::Error for Of {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        assert!(is_held(&Error::new(ErrorKind::ResourceBusy, Of(Held))));
        assert!(is_held(&Error::from_raw_os_error(32)));
        assert!(!is_held(&Error::from(ErrorKind::ResourceBusy)));
        assert!(!is_held(&Error::other("is open in another program")));
        assert!(comes_from_held(&anyhow::Error::new(Of(Held)).context("a")));
        assert!(!comes_from_held(&anyhow::anyhow!("{Held}")));
    }

    /// The entry itself is opened: a file and a folder, for more than to read.
    #[test]
    fn an_entry_is_opened_as_itself() {
        const WRITE_DAC: u32 = 0x4_0000;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir);
        for at in [dir.path(), &path] {
            let opened = open_itself(at, WRITE_DAC, Deadline::one_ask()).expect("opens");
            let is_dir = opened.metadata().expect("its attributes").is_dir();
            assert_eq!(is_dir, at == dir.path());
        }
        let link = dir.path().join("link");
        let made = std::process::Command::new(r"C:\Windows\System32\cmd.exe")
            .args(["/c", "mklink", "/J"])
            .args([link.as_path(), dir.path()])
            .output()
            .expect("cmd runs");
        assert!(made.status.success(), "mklink /J: {made:?}");
        let opened = open_itself(&link, 0, Deadline::one_ask()).expect("opens");
        assert!(opened.metadata().expect("its attributes").is_symlink());

        let _holder = Holder::of(&path, Kind::Filter);
        let opened = within(AT_ONCE, move || {
            open_itself(&path, WRITE_DAC, Deadline::for_a_start())
        });
        assert!(is_held(&opened.expect("ends").expect_err("held")));
    }

    /// Asked again until it is let go of, or the time is over.
    #[test]
    fn an_act_is_done_again_until_it_is_not_held_or_the_time_is_over() {
        let mut left = 3;
        let answer = again(
            Deadline::after(AT_ONCE),
            |n| *n > 0,
            || {
                left -= 1;
                left
            },
        );
        assert_eq!(answer, 0);
        let mut asked = 0;
        let until = Deadline::after(Duration::from_millis(100));
        assert!(again(
            until,
            |held| *held,
            || {
                asked += 1;
                true
            }
        ));
        assert!(asked > 1 && until.passed(), "{asked} times");
        asked = 0;
        again(Deadline::one_ask(), |()| true, || asked += 1);
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_full_path_is_named_as_nt_names_it() {
        for (path, nt) in [
            (r"C:\a\b.exe", r"\??\C:\a\b.exe"),
            (r"\\?\C:\a\b.exe", r"\??\C:\a\b.exe"),
            (r"\\server\share\b.exe", r"\??\UNC\server\share\b.exe"),
            (r"\\?\UNC\server\share\b.exe", r"\??\UNC\server\share\b.exe"),
            (r"\\.\pipe\x", r"\??\pipe\x"),
        ] {
            assert_eq!(String::from_utf16_lossy(&nt_name(Path::new(path))), nt);
        }
    }
}
