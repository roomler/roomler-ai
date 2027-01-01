// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Opens and changes of a file that never wait for another program that has it
//! open. Windows only.
//!
//! `NtCreateFile` with `FILE_COMPLETE_IF_OPLOCKED` answers at once, and the
//! caller decides.
//!
//! | Call | Does |
//! |---|---|
//! | [`open_to_read`], [`read_to_string`] | the open asked again every 10 ms until its [`Deadline`]: a program that lets go by then changes nothing. After it, the error [`is_held`] knows. The file is open twice while it is read ([`Twice`]) |
//! | [`beside`], [`Twice::of`] | the second open of a file that is open already, from its handle: for what is read from it or written to it |
//! | [`keep`], [`keep_program_of`] | the same open, made twice, of a file that Windows opens for us next: a program to start, a file to copy or to map. Both stay open across that call |
//! | [`spawn_kept`], [`output_kept`], [`keep_program`] | the start of a program that is not ours, by its full path ([`windows_tool`], [`on_the_path`]), with its file kept |
//! | [`keep_open`], [`keep_beside_the_program`] | the same, of files that a program loads by itself after its start, or that this one loads: open for as long as the caller likes |
//! | [`change`], [`change_onto`], [`change_while`] | a delete, a rename and a DACL set of a file that is open already, by its handle: ended at the [`Deadline`], with the file as it was. A rename goes through the open that [`change_onto`] hands out |
//! | [`read`], [`write`], [`write_aside`], [`open_in_place`], [`to_rename`], [`rename`], [`remove`], [`rename_by_path`], [`remove_by_path`] | what `std::fs` does by path, for a file outside the machine folder |
//! | the opens of `machine_tree` in `crates/agent-core` | the same way of asking, for an entry opened as itself or below a held folder ([`open_itself`], [`ask`], [`again`]) |
//!
//! ⚠️ "Held" says nothing about the file but that another program has it. It is
//! never "not there", never "not ours" and never "checked": each caller decides
//! what it does without the file.
//!
//! ⚠️ One [`Deadline`] covers one pass, not one call, so that ten held files
//! cost what one does.
//!
//! ⚠️ The first change starts a thread, which stays. A library that is unloaded while its
//! process goes on ends it first ([`end_the_thread`]).
//!
//! ⚠️ A file that stays open here is open TWICE, each an open of its own to
//! read, append or execute, never one handle duplicated: [`keep`] for a call of
//! Windows, [`Twice`] for a read, an append and a flush of ours.
//! `nobody_takes_a_kept_file` and `nobody_takes_a_file_that_is_open_twice`
//! measure it for every kind of oplock.
//!
//! ⚠️ No open that OVERWRITES (`FILE_OVERWRITE`, `FILE_OVERWRITE_IF`,
//! `FILE_SUPERSEDE`) goes through [`ask`]: one that is answered "another program
//! has it" has already cut the file to nothing (measured). A file is made
//! (`FILE_CREATE`), or opened as it is and cut afterwards.
#![cfg_attr(
    test,
    allow(
        clippy::unchecked_time_subtraction,
        reason = "tests take times apart and back-date on purpose (#4640)"
    )
)]
#![cfg(windows)]

use std::fs::File;
use std::io::Read as _;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_COMPLETE_IF_OPLOCKED, FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    HANDLE, NTSTATUS, RtlNtStatusToDosError, STATUS_OPLOCK_BREAK_IN_PROGRESS,
    STATUS_SHARING_VIOLATION, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_EXECUTE, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

mod change;
pub use change::{
    Answer, CHANGE_HAS, CHANGES_HAVE, change, change_onto, change_while, end_the_thread,
    others_have, to_be_ended,
};
mod files;
pub use files::{
    open_in_place, remove, remove_by_path, rename, rename_by_path, to_rename, write, write_aside,
};
mod tools;
pub use tools::{
    keep_program, on_the_path, output_kept, spawn_kept, system_directory, windows_tool,
};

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

    /// Whether what a pass's changes have after it is used up as well.
    fn long_passed(self) -> bool {
        Instant::now() >= self.0 + CHANGES_HAVE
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

/// [`Held`], with the file it says it of.
#[derive(Debug)]
struct HeldAt(PathBuf);

impl std::fmt::Display for HeldAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {Held}", self.0.display())
    }
}

impl std::error::Error for HeldAt {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&Held)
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
            not_ahead(path, &e);
            Ok(Kept { files: None })
        }
    }
}

/// `path` could not be opened ahead of its use, for a reason other than a hold.
fn not_ahead(path: &Path, e: &std::io::Error) {
    if first_time(path, e.raw_os_error()) {
        #[cfg(any(test, feature = "tracing"))]
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "the file could not be opened ahead of its use, which goes on without that"
        );
    }
}

const AS_A_START_OPENS_IT: u32 = FILE_READ_DATA | FILE_EXECUTE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

/// Files that this process has open, twice each, for as long as this is
/// ([`keep_open`]). No child gets them.
#[derive(Debug)]
#[must_use = "the files are kept only while this is"]
pub struct KeptOpen {
    #[allow(dead_code)] // Open is all they have to be.
    files: Vec<[File; 2]>,
}

/// Those of the files `names` that are in the folder `dir`, open until the
/// answer is dropped: a program and what it loads by itself once it is started,
/// where [`keep`] is over. Meanwhile nobody takes one of them.
///
/// They are in nobody's way: they share everything, so each can be moved,
/// replaced and deleted, and its name is free then. What comes to the name
/// afterwards is another file, and is not kept.
///
/// An error only where another program has one of them past `until`
/// ([`is_held`]), and then none is kept. One that cannot be opened for another
/// reason is left out, as [`keep`] does, and one that is not there without a
/// word.
pub fn keep_open(dir: &Path, names: &[&str], until: Deadline) -> std::io::Result<KeptOpen> {
    let mut files = Vec::with_capacity(names.len());
    for name in names {
        let path = dir.join(name);
        let one = || {
            open(
                &path,
                AS_A_START_OPENS_IT,
                EVERYTHING,
                FILE_NON_DIRECTORY_FILE,
                until,
            )
        };
        match one().and_then(|first| Ok([first, one()?])) {
            Ok(both) => files.push(both),
            Err(e) if is_held(&e) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ResourceBusy,
                    HeldAt(path),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => not_ahead(&path, &e),
        }
    }
    Ok(KeptOpen { files })
}

/// [`keep_open`] of the file `name` in the folder of this program, across its
/// load. Where none is there, Windows looks for it elsewhere, and none is kept.
pub fn keep_beside_the_program(name: &str, until: Deadline) -> std::io::Result<KeptOpen> {
    let program = std::env::current_exe()?;
    keep_open(program.parent().unwrap_or(&program), &[name], until)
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

/// What a file is opened for a second time ([`beside`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum For {
    /// To be read.
    Read,
    /// To be written to: appended to, or filled when it has just been made.
    Append,
}

impl For {
    fn access(self) -> u32 {
        FILE_READ_ATTRIBUTES
            | SYNCHRONIZE
            | match self {
                Self::Read => FILE_READ_DATA,
                Self::Append => FILE_APPEND_DATA,
            }
    }
}

/// The file behind `file`, opened once more: from that handle, with no name
/// looked up, for `what` and its attributes, sharing everything. While both
/// are open, what is read from it, appended to it and flushed waits for no
/// other program.
///
/// An error only where another program has the file past `until`
/// ([`is_held`]): `file` is to be closed then, and nothing done through it.
/// `Ok(None)`: it could not be opened again for any other reason (it has been
/// deleted, the file system does not know the way we ask), and its use goes on
/// with the one handle, as it always has.
///
/// ⚠️ `file` has to be open to read, to write or to execute itself. An open
/// for the attributes alone is none.
pub fn beside(file: &File, what: For, until: Deadline) -> std::io::Result<Option<File>> {
    #[cfg(any(test, feature = "test-fixtures"))]
    test_support::run_between();
    let root = file.as_raw_handle() as HANDLE;
    match open_named(
        root,
        &mut [],
        FILE_OPEN,
        what.access(),
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        until,
    ) {
        Ok(second) => Ok(Some(second)),
        Err(e) if is_held(&e) => Err(e),
        Err(_) => Ok(None),
    }
}

/// A file that this process has open twice ([`beside`]), for as long as this
/// is: the first of the two, to read or to write through.
#[derive(Debug)]
pub struct Twice {
    file: File,
    /// `None`: it could not be opened again, for a reason other than a hold.
    #[allow(dead_code)] // Open is all it has to be.
    second: Option<File>,
}

impl Twice {
    /// `file` with its second open for `what`. One that another program has
    /// past `until` is closed, and that is the error.
    pub fn of(file: File, what: For, until: Deadline) -> std::io::Result<Self> {
        let second = beside(&file, what, until)?;
        Ok(Self { file, second })
    }

    /// The same file through two new handles that append to it and read its
    /// attributes, nothing more, whatever these two were opened for.
    pub fn for_appending(self, until: Deadline) -> std::io::Result<Self> {
        match beside(&self.file, For::Append, until)? {
            Some(appends) => Self::of(appends, For::Append, until),
            None => Ok(self),
        }
    }

    /// `File::set_len`, ended at `until` as [`change`] ends one, with the length as
    /// it was.
    pub fn set_len(&mut self, len: u64, until: Deadline) -> std::io::Result<()> {
        files::cut(&self.file, &mut self.second, len, until)
    }

    /// The second of the two is made once more where it is not there: a
    /// [`Self::set_len`] that found another program may have lost it, and nothing is
    /// to be written then without it. An error as [`beside`] gives one.
    pub fn open_again(&mut self, until: Deadline) -> std::io::Result<()> {
        if self.second.is_none() {
            self.second = beside(&self.file, For::Append, until)?;
        }
        Ok(())
    }

    /// The first of the two, the second closed: for a caller that has the file
    /// open another time itself.
    pub fn into_first(self) -> File {
        self.file
    }
}

impl std::ops::Deref for Twice {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl std::io::Read for Twice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

impl std::io::Seek for Twice {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.file.seek(to)
    }
}

impl std::io::Write for Twice {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// `File::open`, without a wait for another program past `until`, and the same
/// for what is then read from it.
pub fn open_to_read(path: &Path, until: Deadline) -> std::io::Result<Twice> {
    let file = open(
        path,
        FILE_GENERIC_READ,
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE,
        until,
    )?;
    Twice::of(file, For::Read, until)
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

/// `std::fs::read`, without a wait for another program past `until`.
pub fn read(path: &Path, until: Deadline) -> std::io::Result<Vec<u8>> {
    let mut content = Vec::new();
    open_to_read(path, until)?.read_to_end(&mut content)?;
    Ok(content)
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
    open_for(path, FILE_OPEN, access, shares, options, until)
}

/// [`open`], where `disposition` says what is done where no file is there.
fn open_for(
    path: &Path,
    disposition: u32,
    access: u32,
    shares: u32,
    options: u32,
    until: Deadline,
) -> std::io::Result<File> {
    let mut name = nt_name(&std::path::absolute(path)?);
    open_named(
        std::ptr::null_mut(),
        &mut name,
        disposition,
        access,
        shares,
        options | FILE_SYNCHRONOUS_IO_NONALERT,
        until,
    )
}

/// [`open_for`] of `name` below the handle `root`, or a full name with none,
/// with `options` alone. An empty name is what `root` itself has open.
fn open_named(
    root: HANDLE,
    name: &mut [u16],
    disposition: u32,
    access: u32,
    shares: u32,
    options: u32,
    until: Deadline,
) -> std::io::Result<File> {
    debug_assert!(matches!(
        disposition,
        FILE_OPEN | FILE_CREATE | FILE_OPEN_IF
    ));
    let bytes = u16::try_from(name.len() * 2)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidFilename))?;
    let name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_mut_ptr(),
    };
    let what = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root,
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let (status, handle, _) = ask(until, |handle, io| {
        // SAFETY: `what` points at `name`, and `name` into its buffer: all
        // outlive the call, which writes to `handle` and `io` alone. `root` is
        // null or a live handle of the caller's.
        unsafe {
            NtCreateFile(
                handle,
                access,
                &what,
                io,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                shares,
                disposition,
                options | FILE_COMPLETE_IF_OPLOCKED,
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
///
/// ⚠️ Never for an open that overwrites: see the module's own words.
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

    use windows_sys::Win32::Foundation::{ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
    };

    /// What a test does between two opens of one file.
    type Between = Box<dyn FnMut()>;

    std::thread_local! {
        static BETWEEN: std::cell::RefCell<Option<Between>> =
            const { std::cell::RefCell::new(None) };
    }

    /// `act`, right before every second open that this thread makes of a file
    /// ([`super::beside`]) from now on: the place of another program that comes
    /// just then.
    pub fn between_the_opens(act: impl FnMut() + 'static) {
        BETWEEN.set(Some(Box::new(act)));
    }

    /// `act`'s place in [`super::beside`]. What it opens itself has none.
    pub(super) fn run_between() {
        if let Some(mut act) = BETWEEN.take() {
            act();
            BETWEEN.set(Some(act));
        }
    }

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

    /// How long somebody else may have a file that was written a moment ago, or
    /// a program that has just ended: a scanner. Afterwards it is nobody's.
    pub const NOBODYS: Duration = Duration::from_secs(20);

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
            let end = Instant::now() + NOBODYS;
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

        /// Whether its request is over: it was asked, or somebody cancelled it.
        pub fn has_ended(&self) -> bool {
            self.was_asked()
                || std::io::Error::last_os_error().raw_os_error()
                    != Some(ERROR_IO_INCOMPLETE as i32)
        }

        /// The handle that holds the file.
        pub fn file(&self) -> &File {
            &self.file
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

    /// What `act` answers; `None` when `holder` heard of it and it has not
    /// ended `later`. A busy runner may take longer than that for an act that
    /// meets nobody, so the holder tells a wait, and the time does not.
    pub fn done_beside<T: Send + 'static>(
        holder: Option<&Holder>,
        later: Duration,
        act: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(act()));
        let (began, mut asked) = (Instant::now(), None);
        while began.elapsed() < Duration::from_secs(60) {
            if let Ok(answer) = rx.recv_timeout(Duration::from_millis(20)) {
                return Some(answer);
            }
            if holder.is_some_and(Holder::was_asked) {
                let since = asked.get_or_insert_with(Instant::now);
                if since.elapsed() > later {
                    return None;
                }
            }
        }
        None
    }

    /// `change`, which `held` says of its answer that it was ended: again while
    /// `holder`, which it has to wait for, was not asked. A rename takes most of
    /// a second by itself now and then (measured: 1 in 10,000 of files that
    /// nobody has, most take 0.3 ms), and is ended at its limit before it got
    /// to anybody.
    pub fn until_asked<T>(
        holder: &Holder,
        held: impl Fn(&T) -> bool,
        change: impl FnMut() -> T,
    ) -> T {
        let too_early = |answer: &T| held(answer) && !holder.was_asked();
        super::again(super::Deadline::after(NOBODYS), too_early, change)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Holder, Kind, NOBODYS, between_the_opens, done_beside, within};
    use super::*;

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

    /// A holder of `path` who is there first: asked for again while somebody
    /// else still has the file open, a program that has just ended or a
    /// scanner. Every kind is granted on a file that nobody has.
    fn there_first(path: &Path, kind: Kind, access: u32) -> Option<Holder> {
        let end = Instant::now() + NOBODYS;
        loop {
            match Holder::with(path, kind, access, 7) {
                Err(_) if Instant::now() < end => std::thread::sleep(ASK_AGAIN),
                answer => break Some(answer.unwrap_or_else(|e| panic!("{kind:?}: {e}"))),
            }
        }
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

    /// What [`used`] answers; `None` when it waits for `holder`.
    fn used_beside(path: &Path, call: Use, holder: Option<&Holder>) -> Option<std::io::Result<()>> {
        let at = path.to_path_buf();
        done_beside(holder, AT_ONCE, move || used(&at, call))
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
                        let mut holder = comes_first
                            .then(|| there_first(&path, kind, access))
                            .flatten();
                        let at = path.clone();
                        let asked = if comes_first { Duration::ZERO } else { NOBODYS };
                        let kept = done_beside(holder.as_ref(), AT_ONCE, move || {
                            keep(&at, call, Deadline::after(asked))
                        });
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

    const ATTRIBUTES: u32 = 0x80;

    /// `path`, opened once for `what` alone.
    fn once(path: &Path, what: For, until: Deadline) -> std::io::Result<File> {
        let access = what.access();
        open(path, access, EVERYTHING, FILE_NON_DIRECTORY_FILE, until)
    }

    /// The file read from, or appended to and flushed, through `file`.
    fn through(mut file: &File, what: For) -> std::io::Result<()> {
        use std::io::{Seek as _, SeekFrom, Write as _};
        match what {
            For::Read => {
                file.seek(SeekFrom::Start(0))?;
                file.read_exact(&mut [0; 4])
            }
            For::Append => {
                file.write_all(b"a line\n")?;
                file.sync_all()
            }
        }
    }

    /// Every kind of oplock and every access, of a program that was there
    /// before the file is opened and of one that comes after both opens: the
    /// file is held, or what is read from it, appended to it and flushed goes
    /// through.
    #[test]
    fn nobody_takes_a_file_that_is_open_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir);
        drop(Holder::of(&path, Kind::Batch));
        let (mut waited, mut counts) = (Vec::new(), Vec::new());
        for what in [For::Read, For::Append] {
            let (mut held, mut went) = (0, 0);
            for kind in Kind::EVERY {
                for access in ACCESSES {
                    for comes_first in [true, false] {
                        let take = || Holder::with(&path, kind, access, 7).ok();
                        let mut holder = comes_first
                            .then(|| there_first(&path, kind, access))
                            .flatten();
                        let at = path.clone();
                        let asked = if comes_first { Duration::ZERO } else { NOBODYS };
                        let open = done_beside(holder.as_ref(), AT_ONCE, move || {
                            let until = Deadline::after(asked);
                            Twice::of(once(&at, what, until)?, what, until)
                        });
                        let cell = format!("{what:?}, {kind:?} with {access:#x}, {comes_first}");
                        let twice = match open.unwrap_or_else(|| panic!("{cell}: an open waited")) {
                            Ok(twice) => twice,
                            Err(e) => {
                                assert!(comes_first && is_held(&e), "{cell}: {e}");
                                held += 1;
                                continue;
                            }
                        };
                        assert!(twice.second.is_some(), "{cell}");
                        if !comes_first {
                            holder = take();
                        }
                        let act = move || through(&twice, what);
                        match done_beside(holder.as_ref(), AT_ONCE, act) {
                            Some(answer) => {
                                assert!(answer.is_ok(), "{cell}: {answer:?}");
                                went += 1;
                            }
                            // Goes on once the holder is dropped.
                            None => waited.push(cell),
                        }
                        drop(holder);
                    }
                }
            }
            counts.push((held, went));
        }
        assert!(waited.is_empty(), "waited: {waited:#?}");
        // Five accesses. Level 1, batch, RW and RWH are a hold for a read; for an
        // append a filter is one too.
        assert_eq!(counts, [(20, 60), (25, 55)]);
    }

    /// The control of the test above: beside one open, or one and its
    /// duplicate, another program does get the file, and what is done through
    /// it waits.
    #[test]
    fn one_open_and_its_duplicate_are_not_two() {
        for what in [For::Read, For::Append] {
            for duplicated in [false, true] {
                let dir = tempfile::tempdir().expect("tempdir");
                let path = file(&dir);
                drop(Holder::of(&path, Kind::Batch));
                let first = once(&path, what, Deadline::after(AT_ONCE)).expect("nobody has it");
                let _again = duplicated.then(|| first.try_clone().expect("duplicates"));
                let holder = Holder::with(&path, Kind::Rwh, ATTRIBUTES, 7).expect("one is there");
                let act = move || through(&first, what);
                let done = done_beside(Some(&holder), Duration::from_millis(300), act);
                assert!(done.is_none(), "{what:?}, {duplicated}: {done:?}");
            }
        }
    }

    /// Another program that comes between the two opens of a read: the second
    /// says that the file is held, and neither is left open. One that lets go
    /// when it is asked is outwaited.
    #[test]
    fn a_program_that_comes_between_the_opens_of_a_read_holds_the_file() {
        for kind in [Kind::Rw, Kind::Rwh] {
            for lets_go in [false, true] {
                let dir = tempfile::tempdir().expect("tempdir");
                let path = file(&dir);
                drop(Holder::of(&path, Kind::Batch));
                let limit = Duration::from_millis(if lets_go { 8000 } else { 100 });
                let theirs = std::sync::Arc::new(Mutex::new(None));
                let (at, there) = (path.clone(), theirs.clone());
                let read = within(limit + AT_ONCE, move || {
                    let held = at.clone();
                    between_the_opens(move || {
                        let holder = Holder::with(&held, kind, ATTRIBUTES, 7);
                        let holder = holder.expect("one is there");
                        if lets_go {
                            drop(holder.lets_go(Duration::from_millis(50)));
                        } else {
                            *there.lock().unwrap() = Some(holder);
                        }
                    });
                    read_to_string(&at, Deadline::after(limit))
                });
                let read = read.unwrap_or_else(|| {
                    theirs.lock().unwrap().take();
                    panic!("{kind:?}: waited")
                });
                if lets_go {
                    assert_eq!(read.expect("let go"), "0.4.1\n", "{kind:?}");
                    continue;
                }
                let e = read.expect_err("it is held");
                assert!(is_held(&e), "{kind:?}: {e}");
                assert!(theirs.lock().unwrap().take().is_some(), "{kind:?}");
                // Batch is refused while anybody else has the file open.
                assert!(Holder::try_of(&path, Kind::Batch).is_ok(), "{kind:?}");
            }
        }
    }

    /// A file that is open for more can be gone on with to append alone: a
    /// reader that shares no deletion opens it then, and nobody takes it.
    #[test]
    fn a_file_is_gone_on_with_to_append_alone() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const DELETE: u32 = 0x1_0000;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir);
        let until = Deadline::after(AT_ONCE);
        let access = DELETE | For::Append.access();
        let first = open(&path, access, EVERYTHING, FILE_NON_DIRECTORY_FILE, until);
        let more = Twice::of(first.expect("opens"), For::Append, until).expect("twice");
        let mut reads = std::fs::OpenOptions::new();
        reads
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        assert!(reads.open(&path).is_err(), "the control");
        let mut appends = more.for_appending(until).expect("nobody has it");
        assert!(appends.second.is_some());
        assert!(reads.open(&path).is_ok());
        assert!(Holder::with(&path, Kind::Rwh, ATTRIBUTES, 7).is_err());
        std::io::Write::write_all(&mut appends, b"more\n").expect("appends");
        drop(appends);
        assert_eq!(std::fs::read(&path).expect("reads"), b"0.4.1\nmore\n");
    }

    /// A file that cannot be opened again for another reason is no hold: what is
    /// read from it goes on.
    #[test]
    fn a_file_that_cannot_be_opened_again_is_read_as_before() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = file(&dir);
        let first = once(&path, For::Read, Deadline::after(AT_ONCE)).expect("opens");
        // Deleted the old way, it is there until its last handle is closed.
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x400_0000;
        let mut deletes = std::fs::OpenOptions::new();
        let deletes = deletes.access_mode(0x1_0000).share_mode(EVERYTHING);
        let deletes = deletes.custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(&path);
        drop(deletes.expect("opens"));
        let twice = Twice::of(first, For::Read, Deadline::one_ask()).expect("no hold");
        assert!(through(&twice, For::Read).is_ok());
        // A folder has no content to be opened for.
        let folder = open_itself(dir.path(), 0, Deadline::one_ask()).expect("opens");
        let second = beside(&folder, For::Read, Deadline::one_ask());
        assert!(second.expect("no hold").is_none());
    }

    /// Another program that comes between the two opens: the second says that
    /// the file is held, and neither is left open. One that lets go when it is
    /// asked is outwaited there too.
    #[test]
    fn a_program_that_comes_between_the_two_opens_holds_the_file() {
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
        let kept = keep(&path, Use::Start, Deadline::after(NOBODYS)).expect("nobody has it");
        let mut first = run().expect("starts");
        let again = keep(&path, Use::Start, Deadline::one_ask()).expect("it runs, and is kept");
        assert!(again.files.is_some());
        let second = run();
        drop((kept, again));
        let aside = super::again(Deadline::after(NOBODYS), refused_for_now, || {
            std::fs::rename(&path, dir.path().join("aside.exe"))
        });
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

    /// Of a change by the standard library: a scanner has the file.
    fn refused_for_now(changed: &std::io::Result<()>) -> bool {
        changed.as_ref().is_err_and(is_held)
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

    /// Whatever another program takes of a library that is kept open, a program
    /// that loads it has it at once, as one does that nobody has.
    #[test]
    fn a_library_that_is_kept_open_loads_whoever_comes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut granted, mut wrong) = (0, Vec::new());
        for kind in Kind::EVERY {
            for access in [0x80, 0x8000_0000] {
                for shares in [7, 0] {
                    let name = format!("{kind:?}-{access:x}-{shares}.dll");
                    let path = dir.path().join(&name);
                    std::fs::copy(r"C:\Windows\System32\version.dll", &path).expect("a library");
                    drop(Holder::of(&path, Kind::Batch));
                    let until = Deadline::after(AT_ONCE);
                    let _kept = keep_open(dir.path(), &[&name], until).expect("nobody has it");
                    let Ok(_theirs) = Holder::with(&path, kind, access, shares) else {
                        continue;
                    };
                    granted += 1;
                    if !loads(&path) {
                        wrong.push(name);
                    }
                }
            }
        }
        assert!(granted > 0, "nobody could have it at all");
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// Whether a program that loads `library` does so and ends.
    fn loads(library: &Path) -> bool {
        let program = std::env::current_exe().expect("this program");
        let mut child = std::process::Command::new(program)
            .args(["--exact", "tests::the_library_that_a_test_names_loads"])
            .env(LIBRARY, library)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("this program starts");
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.try_wait().expect("asks") {
                return status.success();
            }
            if Instant::now() > end {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    const LIBRARY: &str = "ROOMLER_TEST_LIBRARY";

    /// Run by [`loads`], with a library to load. By itself it has none.
    #[test]
    fn the_library_that_a_test_names_loads() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryW(name: *const u16) -> HANDLE;
        }
        let Some(library) = std::env::var_os(LIBRARY) else {
            return;
        };
        let name: Vec<u16> = library.encode_wide().chain([0]).collect();
        // SAFETY: a null-terminated name that outlives the call, of a copy of a
        // library of Windows' own.
        let library = unsafe { LoadLibraryW(name.as_ptr()) };
        assert!(!library.is_null(), "{}", std::io::Error::last_os_error());
    }

    /// One that somebody has is said by its name, and none is kept then. One that
    /// is not there is no hold.
    #[test]
    fn of_files_to_keep_open_one_in_use_is_named_and_a_missing_one_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["a.exe", "b.dll"] {
            std::fs::write(dir.path().join(name), "x").expect("writes");
        }
        let all = ["a.exe", "missing.dll", "b.dll"];
        let folder = dir.path().to_path_buf();
        let ask = move || {
            let folder = folder.clone();
            within(AT_ONCE, move || {
                keep_open(&folder, &all, Deadline::one_ask())
            })
            .expect("it waits")
        };
        for shares in [7, 0] {
            let theirs = Holder::sharing(&dir.path().join("b.dll"), Kind::Batch, shares);
            let e = ask().expect_err("held");
            assert!(is_held(&e) && e.to_string().contains("b.dll"), "{e}");
            assert!(comes_from_held(
                &anyhow::Error::from(e).context("not started")
            ));
            drop(theirs);
        }
        drop(Holder::of(&dir.path().join("a.exe"), Kind::Batch));
        assert_eq!(ask().expect("free").files.len(), 2);
    }

    /// What is kept open is in no update's way: each file can be written to,
    /// moved aside and deleted, and a new one comes to its name.
    #[test]
    fn files_that_are_kept_open_are_in_nobodys_way() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = program(&dir);
        let aside = dir.path().join("aside.tmp");
        drop(Holder::of(&path, Kind::Batch));
        let until = Deadline::after(AT_ONCE);
        let _kept = keep_open(dir.path(), &["program.exe"], until).expect("nobody has it");
        // To write, sharing reading alone.
        let mut to_write = std::fs::OpenOptions::new();
        let to_write = to_write.write(true).share_mode(1).open(&path);
        drop(to_write.expect("opens to write"));
        std::fs::rename(&path, &aside).expect("moved aside");
        std::fs::write(&path, "new").expect("a new one");
        std::fs::remove_file(&aside).expect("the old one goes");
        assert!(!aside.exists(), "and its name with it");
        assert_eq!(std::fs::read(&path).expect("reads"), b"new");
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

        let holder = Holder::of(&path, Kind::Filter);
        let opened = done_beside(Some(&holder), AT_ONCE, move || {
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
