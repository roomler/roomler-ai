// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The hosts file as a file (#5247): it is read, and it gets new content. Which
//! bytes those are is [`super`]'s business; every open of the file is here.
//!
//! ⚠️ On Windows none of them waits for another program that has the file open, or the
//! new one: each asks once, in [`by_name`], and one that is held is an error like any
//! other. The next tick makes another pass, and a last pass is made again for a moment
//! ([`super::last_pass`]).

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

#[cfg(windows)]
use roomler_no_wait::{Deadline, Twice as Opened, change, open_to_read};

/// How the content got there.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Way {
    /// A new file took the old one's place in one step, or there was no old one.
    New,
    /// The old file was written, and why.
    InPlace(String),
}

/// What the file holds.
///
/// ⚠️ Only a file that is not there counts as empty (it is always present on
/// Windows, and effectively always on Unix). Any other read that fails is an error:
/// taken as empty, the file came back without its other lines (#5242).
pub(super) fn read(path: &Path) -> io::Result<Vec<u8>> {
    match by_name::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    }
}

/// Give the file at `path`, read as `original`, the content `next`.
///
/// A new file takes its place in one step, so whatever stops this run, there is a
/// whole file with that name: the old one or the new one. Where that cannot be done
/// the file is written in place, and stays the one it was. To write nothing there
/// would stop the fallback on exactly the managed hosts it exists for.
///
/// ⚠️ A link is always written through. The file it leads to is in a folder that is
/// not ours to make files in, and a new file at `path` would be a link no more.
pub(super) fn write(path: &Path, original: &[u8], next: &[u8]) -> io::Result<Way> {
    let why = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => match replace(path, original, next) {
            Ok(()) => return Ok(Way::New),
            Err(e) => e.to_string(),
        },
        Ok(_) => "it is a link".into(),
        Err(_) => {
            write_in_place(path, original, next)?;
            return Ok(Way::New);
        }
    };
    write_in_place(path, original, next)?;
    Ok(Way::InPlace(why))
}

/// Every step before the last one is on the new file alone, and one that fails
/// takes that file away again. The content is on the disk before the rename: a power
/// cut leaves no name with an empty file behind it.
///
/// ⚠️ On Windows that is done through a handle that the file was made with or renamed
/// by, never by its name alone: it has the old file's rights, and where those let
/// nobody delete, the rename is refused and so is a removal by name (#5353). It is
/// done only while the file has its temporary name (`by_name::or_gone`).
fn replace(path: &Path, original: &[u8], next: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("roomler-tmp");
    // One that a killed run left. The new one is always made, never opened.
    let _ = by_name::remove(&tmp);
    let done = create_like(path, &tmp)
        .and_then(|new| by_name::to_fill(new, &tmp))
        .and_then(|mut new| {
            let filled = new
                .write_all(next)
                .and_then(|()| new.sync_all())
                .and_then(|()| still(&read(path)?, original));
            match filled {
                Ok(()) => by_name::rename(new, &tmp, path),
                Err(e) => {
                    by_name::give_up(new, &tmp);
                    Err(e)
                }
            }
        });
    if done.is_err() {
        let _ = by_name::remove(&tmp);
    }
    done
}

/// Through one handle, from the first byte that differs: the lines above our block
/// are not written again. The end is cut last, and where the content does not fit,
/// what was there is put back, for which there was room.
fn write_in_place(path: &Path, original: &[u8], next: &[u8]) -> io::Result<()> {
    let mut file = by_name::open_in_place(path, original.is_empty())?;
    let mut held = Vec::new();
    file.read_to_end(&mut held)?;
    still(&held, original)?;

    let same = original.iter().zip(next).take_while(|(a, b)| a == b);
    let same = same.count();
    let mut put = |content: &[u8]| {
        by_name::to_write_on(&mut file)?;
        file.seek(SeekFrom::Start(same as u64))?;
        file.write_all(&content[same..])?;
        by_name::set_len(&mut file, content.len() as u64)
    };
    if let Err(e) = put(next) {
        let _ = put(original);
        return Err(e);
    }
    file.sync_all()
}

/// Somebody else's change since the read is not written over. The next pass reads it.
fn still(held: &[u8], original: &[u8]) -> io::Result<()> {
    if held == original {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::ResourceBusy,
        "it was changed at the same moment",
    ))
}

/// Somebody else is at the file: another try in a moment may do what this one did not.
pub(super) fn somebody_is_there(e: &io::Error) -> bool {
    #[cfg(windows)]
    if roomler_no_wait::is_held(e) {
        return true;
    }
    e.kind() == io::ErrorKind::ResourceBusy
}

/// What the standard library does by name. Nobody makes it wait here.
#[cfg(not(windows))]
mod by_name {
    use super::*;

    pub(super) type Opened = File;
    pub(super) use std::fs::{read, remove_file as remove};

    pub(super) fn to_fill(new: File, _tmp: &Path) -> io::Result<Opened> {
        Ok(new)
    }

    /// The caller removes it by its name, which is the folder's to allow.
    pub(super) fn give_up(_: Opened, _tmp: &Path) {}

    pub(super) fn rename(new: Opened, tmp: &Path, path: &Path) -> io::Result<()> {
        drop(new);
        std::fs::rename(tmp, path)
    }

    /// Made where none is, if `make`.
    pub(super) fn open_in_place(path: &Path, make: bool) -> io::Result<Opened> {
        let mut how = OpenOptions::new();
        how.read(true).write(true).create(make).truncate(false);
        how.open(path)
    }

    pub(super) fn to_write_on(_: &mut Opened) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn set_len(file: &mut Opened, len: u64) -> io::Result<()> {
        file.set_len(len)
    }
}

/// The same without a wait for another program (`roomler_no_wait`).
///
/// ⚠️ A file is open twice while it is read and written ([`Opened`]).
#[cfg(windows)]
mod by_name {
    use super::*;
    use roomler_no_wait::For;
    use std::ffi::OsString;
    use std::os::windows::{ffi::OsStringExt as _, io::AsRawHandle as _};
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem::{FileNameInfo, GetFileInformationByHandleEx};

    pub(super) fn read(path: &Path) -> io::Result<Vec<u8>> {
        roomler_no_wait::read(path, Deadline::one_ask())
    }

    pub(super) fn remove(path: &Path) -> io::Result<()> {
        roomler_no_wait::remove_by_path(path, Deadline::one_ask())
    }

    pub(super) fn to_fill(new: File, tmp: &Path) -> io::Result<Opened> {
        // The same open by a second handle: an error closes the first.
        let made = or_gone(&new, tmp, new.try_clone())?;
        let filling = Opened::of(new, For::Append, Deadline::one_ask());
        or_gone(&made, tmp, filling)
    }

    pub(super) fn give_up(new: Opened, tmp: &Path) {
        // Its second open would count as another program's.
        delete(&new.into_first(), tmp);
    }

    /// What was `done` with the `new` file, made at `tmp`. Where that failed, the file
    /// is deleted through this handle, which may do that whatever rights the file has by
    /// now.
    pub(super) fn or_gone<T>(new: &File, tmp: &Path, done: io::Result<T>) -> io::Result<T> {
        if done.is_err() {
            delete(new, tmp);
        }
        done
    }

    /// ⚠️ The one delete by a handle here, and only of a file that has the name `tmp`
    /// still. A handle follows its file: after a rename that took effect and yet answered
    /// an error, it is the hosts file's.
    fn delete(new: &File, tmp: &Path) {
        if name_of(new).is_some_and(|name| tmp.file_name() == Some(name.as_os_str())) {
            let _ = roomler_no_wait::remove(new, Deadline::one_ask());
        }
    }

    /// The name that `file` has now, without its folder.
    fn name_of(file: &File) -> Option<OsString> {
        /// `FILE_NAME_INFO`: the length in bytes, then the longest path there is.
        const WORDS: usize = 1 + 0x8000 / 2;
        let mut info = vec![0u32; WORDS];
        // SAFETY: a live handle; `info` is as long as it says, and aligned for the
        // struct that the class names.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileNameInfo,
                info.as_mut_ptr().cast(),
                std::mem::size_of_val(&info[..]) as u32,
            )
        };
        if ok == 0 {
            return None;
        }
        let length = info[0] as usize / 2;
        let units = info[1..]
            .iter()
            .flat_map(|&two| [two as u16, (two >> 16) as u16]);
        let path = PathBuf::from(OsString::from_wide(&units.take(length).collect::<Vec<_>>()));
        path.file_name().map(OsString::from)
    }

    /// By a handle, and not by its name: see `create_like`. It is one that cannot
    /// write, so that the file is there for a program that shares no writing.
    pub(super) fn rename(new: Opened, tmp: &Path, path: &Path) -> io::Result<()> {
        // An error here refuses no right, so the caller removes the file by its name.
        let new = roomler_no_wait::to_rename(new, Deadline::one_ask())?;
        let renamed = roomler_no_wait::rename(&new, path, Deadline::one_ask());
        or_gone(&new, tmp, renamed)
    }

    /// Made where none is, if `make`.
    pub(super) fn open_in_place(path: &Path, make: bool) -> io::Result<Opened> {
        roomler_no_wait::open_in_place(path, make, Deadline::one_ask())
    }

    /// Both opens are there. One that was held as its end was cut may have lost one.
    pub(super) fn to_write_on(file: &mut Opened) -> io::Result<()> {
        file.open_again(Deadline::one_ask())
    }

    pub(super) fn set_len(file: &mut Opened, len: u64) -> io::Result<()> {
        file.set_len(len, Deadline::one_ask())
    }
}

/// A new file at `tmp`, empty, with the owner, the group and the mode of the file at
/// `path`, and with what else says who may use it. An error where that cannot be: the
/// file is written in place then, and keeps all of it.
///
/// The owner is set only where it is another one, for that takes a right of its own.
#[cfg(unix)]
fn create_like(path: &Path, tmp: &Path) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, fchown};
    let old = File::open(path)?;
    let new = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp)?;
    let (is, wanted) = (new.metadata()?, old.metadata()?);
    if (is.uid(), is.gid()) != (wanted.uid(), wanted.gid()) {
        fchown(&new, Some(wanted.uid()), Some(wanted.gid()))?;
    }
    #[cfg(target_os = "linux")]
    copy_attributes(&old, &new)?;
    #[cfg(target_os = "macos")]
    if has_access_list(&old)? || has_access_list(&new)? {
        return Err(io::Error::other(
            "it, or a new file in its folder, has an access list",
        ));
    }
    // Last: a new owner changes it, and so does an access list.
    new.set_permissions(wanted.permissions())?;
    Ok(new)
}

/// A new file has its access list, if any, and its SELinux label from its folder. The
/// hosts file has its own: the list somebody gave it or none, and `net_conf_t`.
#[cfg(target_os = "linux")]
fn copy_attributes(old: &File, new: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    if attribute(old, c"system.nfs4_acl")?.is_some() {
        // The server's, and it changes with the mode.
        return Err(io::Error::other("it has an access list of NFS"));
    }
    for name in [c"system.posix_acl_access", c"security.selinux"] {
        let wanted = attribute(old, name)?;
        if wanted == attribute(new, name)? {
            continue;
        }
        let new = new.as_raw_fd();
        // SAFETY: a live descriptor, a name that ends in NUL, and a value as long as
        // it says.
        let rc = unsafe {
            match &wanted {
                Some(value) => {
                    libc::fsetxattr(new, name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
                }
                None => libc::fremovexattr(new, name.as_ptr()),
            }
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The extended attribute with this `name`. `None` where the file has none, or its file
/// system knows none.
#[cfg(target_os = "linux")]
fn attribute(file: &File, name: &std::ffi::CStr) -> io::Result<Option<Vec<u8>>> {
    use std::os::fd::AsRawFd as _;
    // No value is longer.
    let mut value = vec![0u8; 1 << 16];
    // SAFETY: a live descriptor, a name that ends in NUL, and a buffer as long as it
    // says.
    let len = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if let Ok(len) = usize::try_from(len) {
        value.truncate(len);
        return Ok(Some(value));
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(None),
        _ => Err(e),
    }
}

/// Whether a file has an access list.
///
/// It is not copied to a new file: `fcopyfile`, which does that, leaves out the entries
/// that a file has from its folder.
#[cfg(target_os = "macos")]
fn has_access_list(file: &File) -> io::Result<bool> {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd as _;
    /// `ACL_TYPE_EXTENDED` of `<sys/acl.h>`, the one kind macOS has.
    const EXTENDED: c_int = 0x100;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_free(list: *mut c_void) -> c_int;
    }
    // SAFETY: a live descriptor and a known kind; the list is given back once.
    let list = unsafe { acl_get_fd_np(file.as_raw_fd(), EXTENDED) };
    if !list.is_null() {
        // SAFETY: the list from above, which nothing else has.
        unsafe { acl_free(list) };
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOENT) => Ok(false),
        _ => Err(e),
    }
}

/// A new file at `tmp`, empty, with the owner, the group, the access rights and the
/// attributes of the file at `path`. Its handle may rename it too, and delete it: the
/// rights that it gets here need not give us that once more.
///
/// ⚠️ Not `ReplaceFileW`, which keeps most of this by itself: it takes two steps, and
/// after two of its errors no file has the name. The next pass would take that for an
/// empty file, and the lines of others would be gone.
#[cfg(windows)]
fn create_like(path: &Path, tmp: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, WRITE_DAC, WRITE_OWNER,
    };
    const KEPT: u32 = FILE_ATTRIBUTE_ARCHIVE
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
        | FILE_ATTRIBUTE_SYSTEM;

    let old = open_to_read(path, Deadline::one_ask())?;
    let attributes = old.metadata()?.file_attributes();
    if attributes & FILE_ATTRIBUTE_READONLY != 0 {
        // Windows would refuse the rename, on every tick.
        return Err(io::Error::other("it is read-only"));
    }
    let new = OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_WRITE | WRITE_DAC | WRITE_OWNER | DELETE)
        .attributes(attributes & KEPT)
        .open(tmp)?;
    by_name::or_gone(&new, tmp, copy_rights(&old, &new))?;
    Ok(new)
}

/// The owner and the group are set only where they are others, for that takes a right
/// of its own: the usual file, of SYSTEM, needs none for a daemon that runs as SYSTEM.
/// The list of rights is set as it is, with the marks of what it has from its folder.
#[cfg(windows)]
pub(super) fn copy_rights(old: &File, new: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, EqualSid, GROUP_SECURITY_INFORMATION, GetKernelObjectSecurity,
        GetSecurityDescriptorControl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SE_DACL_AUTO_INHERIT_REQ, SE_DACL_PROTECTED, SetKernelObjectSecurity,
        SetSecurityDescriptorControl, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    type PartOf = unsafe extern "system" fn(PSECURITY_DESCRIPTOR, *mut PSID, *mut i32) -> i32;
    let checked = |ok: i32| match ok {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    let read = |file: &File| {
        let all =
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let (file, mut len) = (file.as_raw_handle() as HANDLE, 0);
        // SAFETY: a live handle that may read this. The first call has no buffer and
        // gives the length; the second one's is that long, and in u64s, for it is read
        // as a structure.
        unsafe {
            GetKernelObjectSecurity(file, all, null_mut(), 0, &mut len);
            let mut sd = vec![0u64; (len as usize).div_ceil(8)];
            checked(GetKernelObjectSecurity(
                file,
                all,
                sd.as_mut_ptr().cast(),
                len,
                &mut len,
            ))?;
            io::Result::Ok(sd)
        }
    };
    let (mut wanted, mut is) = (read(old)?, read(new)?);
    let wanted: PSECURITY_DESCRIPTOR = wanted.as_mut_ptr().cast();
    let is: PSECURITY_DESCRIPTOR = is.as_mut_ptr().cast();

    // SAFETY: both descriptors are whole ones that Windows just gave, and live to the
    // end of the function; the pointers read from them are into them.
    unsafe {
        let same = |sid: PartOf| {
            let (mut a, mut b, mut default) = (null_mut(), null_mut(), 0);
            checked(sid(wanted, &mut a, &mut default))?;
            checked(sid(is, &mut b, &mut default))?;
            io::Result::Ok(!a.is_null() && !b.is_null() && EqualSid(a, b) != 0)
        };
        let (mut control, mut revision) = (0, 0);
        checked(GetSecurityDescriptorControl(
            wanted,
            &mut control,
            &mut revision,
        ))?;
        // The mark that a list has its folder's entries is kept only on request.
        checked(SetSecurityDescriptorControl(
            wanted,
            SE_DACL_AUTO_INHERIT_REQ,
            SE_DACL_AUTO_INHERIT_REQ,
        ))?;
        let mut what = DACL_SECURITY_INFORMATION;
        what |= match control & SE_DACL_PROTECTED {
            0 => UNPROTECTED_DACL_SECURITY_INFORMATION,
            _ => PROTECTED_DACL_SECURITY_INFORMATION,
        };
        if !same(GetSecurityDescriptorOwner)? {
            what |= OWNER_SECURITY_INFORMATION;
        }
        if !same(GetSecurityDescriptorGroup)? {
            what |= GROUP_SECURITY_INFORMATION;
        }
        // The set asks whoever has opened the new file since it was made.
        change(new, Deadline::one_ask(), || {
            checked(SetKernelObjectSecurity(
                new.as_raw_handle() as HANDLE,
                what,
                wanted,
            ))
        })?
    }
}
