// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `std::fs`' calls by path that change a file, for one outside the machine
//! folder, without a wait for another program that has it open. An error that
//! is [`crate::is_held`] has left the file as it was.

use std::fs::File;
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FileDispositionInfo, FileDispositionInfoEx,
    FileRenameInfo, FileRenameInfoEx, SYNCHRONIZE, SetFileInformationByHandle,
};

use crate::change::{change_asking, others_have_at};
use crate::{
    Deadline, EVERYTHING, For, Twice, beside, change, change_onto, is_held, open_for, open_named,
    others_have,
};

/// `std::fs::write`: `content` is what the file at `path` holds then, made where
/// none is. One that is there keeps its DACL.
pub fn write(path: &Path, content: &[u8], until: Deadline) -> std::io::Result<()> {
    write_through(path, FILE_GENERIC_WRITE, content, until).map(drop)
}

/// [`write`] of a file that is renamed next: the file, open for [`rename`] and
/// [`remove`]. One that cannot be written goes again.
pub fn write_aside(path: &Path, content: &[u8], until: Deadline) -> std::io::Result<File> {
    write_through(path, FILE_GENERIC_WRITE | DELETE, content, until)
}

/// The file at `path`, open to be read and to have its content changed in place, or
/// made where none is, if `make`. A link is followed.
pub fn open_in_place(path: &Path, make: bool, until: Deadline) -> std::io::Result<Twice> {
    let file = open_for(
        path,
        if make { FILE_OPEN_IF } else { FILE_OPEN },
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE,
        until,
    )?;
    Twice::of(file, For::Append, until)
}

/// `File::set_len` of `file` with its `second` open.
///
/// ⚠️ That one would count as another program's: it goes before the question who has
/// the file, and is made again after it.
pub(crate) fn cut(
    file: &File,
    second: &mut Option<File>,
    len: u64,
    until: Deadline,
) -> std::io::Result<()> {
    let others = || {
        *second = None;
        let there = others_have(file, "");
        match beside(file, For::Append, until) {
            Ok(made) => {
                *second = made;
                there
            }
            Err(_) => true,
        }
    };
    change_asking(file, others, until, || file.set_len(len))?
}

fn write_through(
    path: &Path,
    access: u32,
    content: &[u8],
    until: Deadline,
) -> std::io::Result<File> {
    let access = access | FILE_READ_ATTRIBUTES;
    // ⚠️ Opened as it is and cut afterwards, never by an open that overwrites
    // (the crate's own words).
    let file = open_for(
        path,
        FILE_OPEN_IF,
        access,
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE,
        until,
    )?;
    let written = (|| {
        let mut second = beside(&file, For::Append, until)?;
        cut(&file, &mut second, 0, until)?;
        (&file).write_all(content)
    })();
    match written {
        Ok(()) => Ok(file),
        Err(e) => {
            if access & DELETE != 0 {
                let _ = remove(&file, until);
            }
            Err(e)
        }
    }
}

/// `file`, which has been written, open for its [`rename`] alone: opened once more
/// by its handle, and closed. At its new name it is then open to nobody's writing,
/// as after `std::fs::rename`. Where Windows refuses that open, for a reason other
/// than a hold, it is `file` as it was opened.
pub fn to_rename(file: Twice, until: Deadline) -> std::io::Result<File> {
    let opened = open_named(
        file.as_raw_handle() as HANDLE,
        &mut [],
        FILE_OPEN,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        until,
    );
    let to_rename = match opened {
        Ok(opened) => {
            drop(file);
            opened
        }
        Err(e) if is_held(&e) => return Err(e),
        Err(_) => file.into_first(),
    };
    #[cfg(any(test, feature = "test-fixtures"))]
    crate::test_support::run_between();
    Ok(to_rename)
}

/// `std::fs::rename` of `file`, open with `DELETE`, onto the full path `to` of
/// the same volume, where a file is replaced.
pub fn rename(file: &File, to: &Path, until: Deadline) -> std::io::Result<()> {
    const REPLACE: u32 = 1;
    const POSIX: u32 = 2;
    let once = |class, flags| {
        let act = |own: &File| rename_as(own, to, class, flags);
        change_onto(file, || others_have_at(to), until, act)?
    };
    match once(FileRenameInfo, REPLACE) {
        // What is there is open in a program that shares its deletion: the
        // standard library's second way.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            once(FileRenameInfoEx, REPLACE | POSIX).map_err(|_| e)
        }
        done => done,
    }
}

fn rename_as(file: &File, to: &Path, class: i32, flags: u32) -> std::io::Result<()> {
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info: *mut FILE_RENAME_INFO = buf.as_mut_ptr().cast();
    // SAFETY: `buf` is at least `size` zeroed bytes, aligned for the struct and
    // long enough for it, the name and a NUL; the handle is live.
    let ok = unsafe {
        (*info).Anonymous.Flags = flags;
        (*info).FileNameLength = (name.len() * 2) as u32;
        let at = (&raw mut (*info).FileName).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), at, name.len());
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            class,
            info.cast(),
            size as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// [`rename`] of the file at `from`.
pub fn rename_by_path(from: &Path, to: &Path, until: Deadline) -> std::io::Result<()> {
    rename(&to_change(from, until)?, to, until)
}

/// [`remove`] of the file at `path`.
pub fn remove_by_path(path: &Path, until: Deadline) -> std::io::Result<()> {
    remove(&to_change(path, until)?, until)
}

/// The file at `path` for [`rename`] and [`remove`]: a link itself, never what
/// it leads to, and never a folder.
fn to_change(path: &Path, until: Deadline) -> std::io::Result<File> {
    open_for(
        path,
        FILE_OPEN,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        EVERYTHING,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        until,
    )
}

/// `std::fs::remove_file` of `file`, open with `DELETE`: its name is free at
/// once, also while somebody reads the file on.
pub fn remove(file: &File, until: Deadline) -> std::io::Result<()> {
    let at_once = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    match change(file, until, || {
        set_disposition(file, FileDispositionInfoEx, &at_once)
    })? {
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER:
        // a file system without it.
        Err(e) if matches!(e.raw_os_error(), Some(1 | 50 | 87)) => {
            let once_closed = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            change(file, until, || {
                set_disposition(file, FileDispositionInfo, &once_closed)
            })?
        }
        done => done,
    }
}

/// `info` is the struct that `class` names.
fn set_disposition<T>(file: &File, class: i32, info: &T) -> std::io::Result<()> {
    // SAFETY: a live handle; `info` is alive across the call, and its size is
    // its own.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            class,
            std::ptr::from_ref(info).cast(),
            std::mem::size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::test_support::{Holder, Kind, NOBODYS, between_the_opens, done_beside, within};
    use crate::{CHANGES_HAVE, again};

    /// What a call that must not wait may take on a busy runner.
    const AT_ONCE: Duration = Duration::from_secs(3);

    /// The kinds that are in the way of an open to write.
    const STOP_A_WRITE: [Kind; 5] = [Kind::Level1, Kind::Batch, Kind::Filter, Kind::Rw, Kind::Rwh];

    #[test]
    fn a_file_is_written_as_the_standard_library_writes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a");
        let until = Deadline::after(AT_ONCE);
        for content in ["a long one\n", "short\n", ""] {
            write(&path, content.as_bytes(), until).expect("writes");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
        let ours = write(dir.path(), b"x", until).expect_err("a folder");
        let plain = std::fs::write(dir.path(), "x").expect_err("a folder");
        assert_eq!(ours.raw_os_error(), plain.raw_os_error());
    }

    /// The file's second open is our own, never another program: a write of a
    /// file that nobody has goes through at the end of a long pass as well.
    #[test]
    fn a_write_at_the_end_of_a_long_pass_goes_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a");
        std::fs::write(&path, "before").expect("writes");
        // A scanner may still have what was written a moment ago.
        drop(Holder::of(&path, Kind::Batch));
        let long_over = Deadline(Instant::now() - CHANGES_HAVE * 2);
        write(&path, b"new", long_over).expect("nobody has it");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    /// A file that was written is renamed with none of our opens to write left, and
    /// whoever comes just then, the rename ends: the file at the name is the new
    /// one, or it is said that somebody has it and the old one is there.
    #[test]
    fn a_written_file_is_renamed_through_an_open_that_cannot_write() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const SHARES_NO_WRITING: u32 = 1 | 4;
        for kind in [None].into_iter().chain(Kind::EVERY.map(Some)) {
            let dir = tempfile::tempdir().expect("tempdir");
            let (new, name) = (dir.path().join("new"), dir.path().join("name"));
            std::fs::write(&name, "old").expect("writes");
            let theirs = std::sync::Arc::new(std::sync::Mutex::new((false, None)));
            let (at, to, there) = (new.clone(), name.clone(), theirs.clone());
            let done = within(AT_ONCE * 2, move || {
                let mut how = std::fs::OpenOptions::new();
                how.write(true).create_new(true);
                how.access_mode(FILE_GENERIC_WRITE | DELETE);
                let file = Twice::of(how.open(&at)?, For::Append, Deadline::one_ask())?;
                (&*file).write_all(b"new")?;
                between_the_opens(move || {
                    let mut how = std::fs::OpenOptions::new();
                    how.read(true).share_mode(SHARES_NO_WRITING);
                    let reads = how.open(&at).is_ok();
                    let holder = kind.and_then(|kind| Holder::try_of(&at, kind).ok());
                    *there.lock().unwrap() = (reads, holder);
                });
                rename(
                    &to_rename(file, Deadline::one_ask())?,
                    &to,
                    Deadline::one_ask(),
                )
            });
            let (reads, holder) = std::mem::take(&mut *theirs.lock().unwrap());
            assert!(reads, "{kind:?}: an open of ours could still write to it");
            let done = done.unwrap_or_else(|| panic!("{kind:?}: it waits"));
            let left = match &done {
                Ok(()) => "new",
                Err(e) if is_held(e) && holder.is_some() => "old",
                Err(e) => panic!("{kind:?}: {e}"),
            };
            drop(holder);
            assert_eq!(std::fs::read_to_string(&name).unwrap(), left, "{kind:?}");
        }
    }

    /// Whoever has the file, a write ends. It says that the file is held and
    /// has not touched it, or it is done.
    #[test]
    fn a_write_never_waits_for_a_program_that_has_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        for kind in Kind::EVERY {
            let path = dir.path().join(format!("{kind:?}"));
            std::fs::write(&path, "kept, and longer").expect("writes");
            let holder = Holder::of(&path, kind);
            let held = STOP_A_WRITE.contains(&kind);
            // Nobody's leave is needed for the others: one that was ended was
            // slow.
            let slow = |done: &Option<std::io::Result<()>>| {
                !held && matches!(done, Some(Err(e)) if is_held(e))
            };
            let done = again(Deadline::after(NOBODYS), slow, || {
                let at = path.clone();
                let once = move || write(&at, b"new", Deadline::one_ask());
                done_beside(Some(&holder), AT_ONCE, once)
            });
            drop(holder);
            let done = done.unwrap_or_else(|| panic!("{kind:?}: it waited"));
            if held {
                assert!(is_held(&done.expect_err("held")), "{kind:?}");
                let left = std::fs::read_to_string(&path).unwrap();
                assert_eq!(left, "kept, and longer", "{kind:?}");
            } else {
                done.unwrap_or_else(|e| panic!("{kind:?}: {e}"));
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "new", "{kind:?}");
            }
        }
    }

    /// A program that comes right after the open: the write says so, and has
    /// not cut the file.
    #[test]
    fn a_program_that_comes_between_the_opens_of_a_write_holds_the_file() {
        const ATTRIBUTES: u32 = 0x80;
        let dir = tempfile::tempdir().expect("tempdir");
        for kind in [Kind::Rw, Kind::Rwh] {
            let path = dir.path().join(format!("{kind:?}"));
            std::fs::write(&path, "kept").expect("writes");
            drop(Holder::of(&path, Kind::Batch));
            let theirs = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (at, there) = (path.clone(), theirs.clone());
            let done = within(AT_ONCE, move || {
                let held = at.clone();
                between_the_opens(move || {
                    let holder = Holder::with(&held, kind, ATTRIBUTES, 7);
                    *there.lock().unwrap() = Some(holder.expect("one is there"));
                });
                write(&at, b"new", Deadline::one_ask())
            });
            assert!(theirs.lock().unwrap().take().is_some(), "{kind:?}: it came");
            let e = done.expect("it waited").expect_err("it is held");
            assert!(is_held(&e), "{kind:?}: {e}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept", "{kind:?}");
        }
    }

    /// A file is read and written in place, longer or shorter, whoever has it: it says
    /// that the file is held and has not touched it, or it is done.
    #[test]
    fn a_file_written_in_place_never_waits_for_a_program_that_has_it() {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a");
        for kind in Kind::EVERY {
            for new in ["::1 a longer one", "::1 a"] {
                std::fs::write(&path, "::1 b, as is").expect("writes");
                let holder = Holder::of(&path, kind);
                let held = STOP_A_WRITE.contains(&kind);
                let slow = |done: &Option<std::io::Result<String>>| {
                    !held && matches!(done, Some(Err(e)) if is_held(e))
                };
                let done = again(Deadline::after(NOBODYS), slow, || {
                    let at = path.clone();
                    done_beside(Some(&holder), AT_ONCE, move || {
                        let once = Deadline::one_ask();
                        let mut file = open_in_place(&at, false, once)?;
                        let mut was = String::new();
                        file.read_to_string(&mut was)?;
                        file.seek(SeekFrom::Start(4))?;
                        file.write_all(&new.as_bytes()[4..])?;
                        file.set_len(new.len() as u64, once)?;
                        Ok(was)
                    })
                });
                drop(holder);
                let done = done.unwrap_or_else(|| panic!("{kind:?}: it waited"));
                let there = std::fs::read_to_string(&path).unwrap();
                if held {
                    assert!(is_held(&done.expect_err("held")), "{kind:?}");
                    assert_eq!(there, "::1 b, as is", "{kind:?}");
                } else {
                    let was = done.unwrap_or_else(|e| panic!("{kind:?}: {e}"));
                    assert_eq!((was.as_str(), there.as_str()), ("::1 b, as is", new));
                }
            }
        }
    }

    /// Nothing is made where none is asked for, and an empty file where it is.
    #[test]
    fn a_file_to_be_written_in_place_is_made_only_on_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("none");
        let open = |make| open_in_place(&path, make, Deadline::after(AT_ONCE));
        let e = open(false).map(drop).expect_err("not there");
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        assert!(!path.exists());
        open(true).expect("it is made");
        assert_eq!(std::fs::read(&path).unwrap(), b"");
    }

    /// The end of a file with two opens is cut at the end of a long pass as well, and
    /// both are there after it: nobody takes the file for itself.
    #[test]
    fn a_file_keeps_both_its_opens_when_its_end_is_cut() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a");
        std::fs::write(&path, "before").expect("writes");
        drop(Holder::of(&path, Kind::Batch));
        let mut file = open_in_place(&path, false, Deadline::after(AT_ONCE)).expect("opens");
        let long_over = Deadline(Instant::now() - CHANGES_HAVE * 2);
        file.set_len(3, long_over).expect("nobody has it");
        for kind in [Kind::Rw, Kind::Rwh] {
            assert!(Holder::with(&path, kind, 0x80, 7).is_err(), "{kind:?}");
        }
        drop(file);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bef");
    }

    /// So does one that comes after the question who has the file, for which our
    /// second open had to go: it is made again before anything is written.
    #[test]
    fn a_program_that_comes_after_the_question_holds_the_file() {
        const ATTRIBUTES: u32 = 0x80;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a");
        std::fs::write(&path, "kept").expect("writes");
        drop(Holder::of(&path, Kind::Batch));
        let theirs = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (at, there) = (path.clone(), theirs.clone());
        let done = within(AT_ONCE, move || {
            let (held, mut opens) = (at.clone(), 0);
            between_the_opens(move || {
                opens += 1;
                if opens == 2 {
                    let holder = Holder::with(&held, Kind::Rwh, ATTRIBUTES, 7);
                    *there.lock().unwrap() = Some(holder.expect("one is there"));
                }
            });
            write(&at, b"new", Deadline(Instant::now() - CHANGES_HAVE * 2))
        });
        assert!(theirs.lock().unwrap().take().is_some(), "it came");
        assert!(is_held(&done.expect("it waited").expect_err("it is held")));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
    }

    /// One written aside is not left behind by a write that did not go through.
    #[test]
    fn a_file_that_could_not_be_written_aside_goes_again() {
        const ATTRIBUTES: u32 = 0x80;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("aside");
        let theirs = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (at, there) = (path.clone(), theirs.clone());
        let done = within(AT_ONCE, move || {
            let held = at.clone();
            between_the_opens(move || {
                let holder = Holder::with(&held, Kind::Rw, ATTRIBUTES, 7);
                *there.lock().unwrap() = Some(holder.expect("one is there"));
            });
            write_aside(&at, b"new", Deadline::one_ask()).map(drop)
        });
        let done = done.expect("it waited");
        let came = theirs.lock().unwrap().take().is_some();
        assert!(came, "nobody came: {done:?}");
        assert!(is_held(&done.expect_err("it is held")));
        assert!(!path.exists());
    }

    /// By path: whoever has the file, a rename and a delete end. Each says that
    /// the file is held and has left it where it was, or it is done.
    #[test]
    fn a_rename_and_a_delete_by_path_never_wait_for_a_program_that_has_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        for kind in Kind::EVERY {
            for renames in [true, false] {
                std::fs::write(&from, "kept").expect("writes");
                let _ = std::fs::remove_file(&to);
                let holder = Holder::of(&from, kind);
                // Those two cache what they read and let go of it unasked.
                let held = !matches!(kind, Kind::Level2 | Kind::R);
                let slow = |done: &Option<std::io::Result<()>>| {
                    !held && matches!(done, Some(Err(e)) if is_held(e))
                };
                let done = again(Deadline::after(NOBODYS), slow, || {
                    let (from, to) = (from.clone(), to.clone());
                    done_beside(Some(&holder), AT_ONCE, move || match renames {
                        true => rename_by_path(&from, &to, Deadline::one_ask()),
                        false => remove_by_path(&from, Deadline::one_ask()),
                    })
                });
                drop(holder);
                let done = done.unwrap_or_else(|| panic!("{kind:?}, {renames}: it waited"));
                if held {
                    assert!(is_held(&done.expect_err("held")), "{kind:?}, {renames}");
                } else {
                    done.unwrap_or_else(|e| panic!("{kind:?}, {renames}: {e}"));
                }
                assert_eq!(from.exists(), held, "{kind:?}, {renames}");
                assert_eq!(to.exists(), renames && !held, "{kind:?}, {renames}");
            }
        }
    }

    /// A name is free once the file is deleted, as with the standard library, also
    /// while another program that shares that reads the file on.
    #[test]
    fn a_deleted_file_gives_its_name_back_beside_a_reader() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("read");
        let ours = |path: &Path| remove_by_path(path, Deadline::after(AT_ONCE));
        for delete in [|path: &Path| std::fs::remove_file(path), ours] {
            std::fs::write(&path, "old").expect("writes");
            let mut shares = std::fs::OpenOptions::new();
            let reader = shares.read(true).share_mode(7).open(&path).expect("reads");
            delete(&path).expect("it is deleted");
            std::fs::write(&path, "new").expect("the name is free");
            drop(reader);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        }
    }

    /// By path, a folder is not a file, and what is not there is not held: the
    /// standard library's words for both.
    #[test]
    fn a_folder_and_a_name_that_is_not_there_are_refused_by_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (folder, none) = (dir.path().join("folder"), dir.path().join("none"));
        std::fs::create_dir(&folder).expect("a folder");
        let until = Deadline::after(AT_ONCE);
        let e = remove_by_path(&folder, until).expect_err("a folder");
        assert_eq!(e.kind(), std::fs::remove_file(&folder).unwrap_err().kind());
        assert!(rename_by_path(&folder, &none, until).is_err() && folder.is_dir());
        let e = remove_by_path(&none, until).expect_err("not there");
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        let e = rename_by_path(&none, &folder, until).expect_err("not there");
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
    }

    /// A file written aside takes the other's name where nobody has that one,
    /// and leaves it as it was where somebody has it. What the standard library
    /// refuses or replaces is refused or replaced here.
    #[test]
    fn a_file_written_aside_never_waits_for_the_one_it_replaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (aside, to) = (dir.path().join("aside"), dir.path().join("to"));
        let place = |until| {
            let (aside, to) = (aside.clone(), to.clone());
            let placed = within(AT_ONCE, move || {
                let file = write_aside(&aside, b"new", until).expect("nobody's");
                rename(&file, &to, until).inspect_err(|_| remove(&file, until).expect("nobody's"))
            });
            placed.expect("it waited")
        };
        for kind in Kind::EVERY {
            std::fs::write(&to, "kept").expect("writes");
            let holder = Holder::of(&to, kind);
            let done = place(Deadline::one_ask());
            let left = std::fs::read_to_string(&aside);
            assert!(left.is_err(), "{kind:?}: {left:?}");
            drop(holder);
            let now = std::fs::read_to_string(&to).unwrap();
            if Kind::ALL.contains(&kind) {
                assert!(is_held(&done.expect_err("held")), "{kind:?}");
                assert_eq!(now, "kept", "{kind:?}");
            } else {
                assert_eq!(now == "new", done.is_ok(), "{kind:?}: {done:?}");
            }
        }
        std::fs::write(&to, "kept").expect("writes");
        let mut read_only = std::fs::metadata(&to).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(&to, read_only.clone()).unwrap();
        let e = place(Deadline::after(AT_ONCE)).expect_err("read-only");
        std::fs::write(&aside, "new").expect("writes");
        let plain = std::fs::rename(&aside, &to).expect_err("read-only");
        assert_eq!(e.raw_os_error(), plain.raw_os_error());
        #[allow(clippy::permissions_set_readonly_false)]
        read_only.set_readonly(false);
        std::fs::set_permissions(&to, read_only).unwrap();
        let reader = File::open(&to).expect("reads");
        place(Deadline::after(AT_ONCE)).expect("the reader shares its deletion");
        drop(reader);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        let missing = dir.path().join("missing").join("to");
        let file = write_aside(&aside, b"new", Deadline::one_ask()).expect("nobody's");
        assert!(rename(&file, &missing, Deadline::one_ask()).is_err());
    }
}
