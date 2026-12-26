// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The hosts file as a file (#5247): it is read, and it gets new content. Which
//! bytes those are is [`super`]'s business; every open of the file is here.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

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
    match std::fs::read(path) {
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
fn replace(path: &Path, original: &[u8], next: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("roomler-tmp");
    // One that a killed run left. The new one is always made, never opened.
    let _ = std::fs::remove_file(&tmp);
    let done = create_like(path, &tmp)
        .and_then(|mut new| {
            new.write_all(next)?;
            new.sync_all()
        })
        .and_then(|()| still(&read(path)?, original))
        .and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Through one handle, from the first byte that differs: the lines above our block
/// are not written again. The end is cut last, and where the content does not fit,
/// what was there is put back, for which there was room.
fn write_in_place(path: &Path, original: &[u8], next: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(original.is_empty())
        .truncate(false)
        .open(path)?;
    let mut held = Vec::new();
    file.read_to_end(&mut held)?;
    still(&held, original)?;

    let same = original.iter().zip(next).take_while(|(a, b)| a == b);
    let same = same.count();
    let mut put = |content: &[u8]| {
        file.seek(SeekFrom::Start(same as u64))?;
        file.write_all(&content[same..])?;
        file.set_len(content.len() as u64)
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
    Err(io::Error::other("it was changed at the same moment"))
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
/// attributes of the file at `path`.
///
/// ⚠️ Not `ReplaceFileW`, which keeps most of this by itself: it takes two steps, and
/// after two of its errors no file has the name. The next pass would take that for an
/// empty file, and the lines of others would be gone.
#[cfg(windows)]
fn create_like(path: &Path, tmp: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, WRITE_DAC, WRITE_OWNER,
    };
    const KEPT: u32 = FILE_ATTRIBUTE_ARCHIVE
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
        | FILE_ATTRIBUTE_SYSTEM;

    let old = File::open(path)?;
    let attributes = old.metadata()?.file_attributes();
    if attributes & FILE_ATTRIBUTE_READONLY != 0 {
        // Windows would refuse the rename, on every tick.
        return Err(io::Error::other("it is read-only"));
    }
    let new = OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_WRITE | WRITE_DAC | WRITE_OWNER)
        .attributes(attributes & KEPT)
        .open(tmp)?;
    copy_rights(&old, &new)?;
    Ok(new)
}

/// The owner and the group are set only where they are others, for that takes a right
/// of its own: the usual file, of SYSTEM, needs none for a daemon that runs as SYSTEM.
/// The list of rights is set as it is, with the marks of what it has from its folder.
#[cfg(windows)]
fn copy_rights(old: &File, new: &File) -> io::Result<()> {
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
        checked(SetKernelObjectSecurity(
            new.as_raw_handle() as HANDLE,
            what,
            wanted,
        ))
    }
}
