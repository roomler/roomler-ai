// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5330 — the folder an older per-user package was put into by hand, cleaned
//! up once this one is installed.
//!
//! Up to 0.4.261 the per-user MSI took a folder on `msiexec`'s command line.
//! Windows Installer kept no record of it: every component of that package has a
//! registry value for its key path (ICE38 wants that below a profile), and a
//! folder is recorded only through a key path that is a file. So the removal of
//! the old product resolves its folder to the default one and deletes there,
//! where nothing is, and exits 0. The old programs stay, and so does that
//! folder's entry in the account's `PATH`, ahead of the new one: `roomler` in a
//! new window starts the old version.
//!
//! ## Where the folder is learnt from
//!
//! From the entry itself. The old product's `Environment` table wrote it, in a
//! form a person rarely types: a full path with a `\` at its end
//! ([`written_by_the_installer`]). It is the one record of the folder that is
//! still there after the update that left it, so an update puts right what an
//! earlier one left too. An entry alone proves nothing, so the folder has to
//! show itself: its `roomlerd.exe` carries our publisher's signature, and so
//! does its `roomler.exe`, when it has one.
//!
//! ## What is deleted
//!
//! The package's own nine files, and the folder when nothing else is in it
//! ([`PROGRAMS`], [`LIBRARIES`], [`TEXTS`]). A program goes only with our
//! signature on it, a text only when it names Roomler, and a library only when no
//! program of somebody else's in the folder could need it. Each is deleted
//! through a handle of the folder, held from the drive down without following a
//! link (`HeldPath`). Everything else stays, and so does the desktop app: the
//! daemon fetched it (`companion`), not the package, and it can be running. It
//! holds none of the nine, since it is linked without the runtime libraries.
//!
//! ## When nothing is touched
//!
//! - this process does not run from the account's one per-user folder, or `PATH`
//!   does not name that folder yet;
//! - the account's task still runs a program from the old folder: its
//!   registration was refused, and the old daemon is the one the device has;
//! - the per-machine package is in the folder;
//! - the folder is reached through a link, or is not on a fixed disk;
//! - any of the above could not be read.
//!
//! Another account can have its own per-user Roomler in the same folder, and
//! Windows Installer does not say where. Then the entry goes and the files stay
//! (`install_detect::others_in_folder`).
//!
//! A file that something has open keeps all of them: a half-empty folder would
//! be no proof of itself the next time. The entry goes to the end of `PATH`, so a
//! new window starts the new version, and the next update looks again.
//!
//! ## When it runs
//!
//! After the commit (`CleanOldFolder` in `wix/main.wxs`, `Execute='commit'`). A
//! failed update never reaches it, so it leaves the old version whole (#3292).

use std::path::{Path, PathBuf};

use roomler_node_core::machine_tree::HeldPath;

use crate::install_detect::Other;

/// The package's programs, `roomlerd.exe` last: it is what proves the folder.
const PROGRAMS: [&str; 3] = ["roomlerdw.exe", "roomler.exe", DAEMON];
const DAEMON: &str = "roomlerd.exe";
/// Its libraries, by other makers, which other programs ship too.
const LIBRARIES: [&str; 4] = [
    "wintun.dll",
    "msvcp140.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
];
const TEXTS: [&str; 2] = ["LICENSE.txt", "README.txt"];

/// An account's `PATH` as its registry value has it: the type, and the text in
/// UTF-16 with no NUL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserPath {
    kind: u32,
    text: Vec<u16>,
}

/// What the step asks of the machine: the seam of its tests.
pub(crate) trait Machine {
    fn user_path(&self) -> Result<UserPath, String>;
    fn write_user_path(&mut self, path: &UserPath) -> Result<(), String>;
    /// Does the file carry our publisher's signature?
    fn signed_by_us(&self, file: &Path) -> bool;
    /// The programs the account's autostart task runs.
    fn task_runs(&self) -> Result<Vec<String>, String>;
    /// `install_detect::others_in_folder`.
    fn others_in(&self, folder: &Path) -> Result<Option<Other>, &'static str>;
}

/// The entries of a `PATH`, in order.
fn entries(text: &[u16]) -> impl Iterator<Item = &[u16]> {
    text.split(|&unit| unit == u16::from(b';'))
}

/// The folder an entry names, when it has the form Windows Installer writes for
/// a package's folder: `X:\…\`, nothing to fill in, no quotes, no `..`.
fn written_by_the_installer(entry: &[u16]) -> Option<PathBuf> {
    let text = String::from_utf16(entry).ok()?;
    let (drive, below) = text.split_at_checked(3)?;
    let drive = drive.as_bytes();
    let names = below.strip_suffix('\\')?;
    let plain = !names.contains(['/', '%', '"', '<', '>', '|', '*', '?', ':'])
        && names
            .split('\\')
            .all(|name| !matches!(name, "" | "." | ".."));
    (drive[0].is_ascii_alphabetic() && drive[1..] == *b":\\" && plain).then(|| PathBuf::from(text))
}

/// `path` without any entry for `folder`, or with one, the last (`at_the_end`).
/// Every other entry stays as it is and where it is.
fn without(path: &UserPath, folder: &Path, at_the_end: bool) -> UserPath {
    let is_it = |entry: &[u16]| {
        written_by_the_installer(entry).is_some_and(|named| same_text(&named, folder))
    };
    let semicolon = [u16::from(b';')];
    let mut kept: Vec<&[u16]> = entries(&path.text).filter(|e| !is_it(e)).collect();
    if at_the_end {
        kept.extend(entries(&path.text).find(|e| is_it(e)));
    }
    UserPath {
        kind: path.kind,
        text: kept.join(&semicolon[..]),
    }
}

/// Two folders by their text alone, in any case.
fn same_text(a: &Path, b: &Path) -> bool {
    let text = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_lowercase();
    text(a) == text(b)
}

/// What a look at one folder ended in.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    /// Nothing of it is touched, and why.
    Leave(String),
    /// Its entry goes, and its files stay: another account may use them.
    EntryOnly,
    /// These files of the package are in it.
    Clean(Vec<&'static str>),
}

/// Is `folder` on a fixed disk of this computer? One on the network can take
/// a minute to say that it is not there, and a stick can be another computer's
/// too. Asks nothing of the disk itself.
fn on_a_fixed_disk(folder: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_FIXED: u32 = 3;
    let root: PathBuf = folder.components().take(2).collect();
    let root: Vec<u16> = root.to_string_lossy().encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated text that outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

/// The folders the account's `PATH` names in the installer's form that hold a
/// `roomlerd.exe`, but for `own`, the one this package is in. `None` when `PATH`
/// does not name `own`.
fn older_folders(path: &UserPath, own: &Path) -> Option<Vec<PathBuf>> {
    let named: Vec<PathBuf> = entries(&path.text)
        .filter_map(written_by_the_installer)
        .filter(|folder| on_a_fixed_disk(folder))
        .collect();
    let is_own = |folder: &Path| crate::install_cleanup::same_dir(folder, own);
    if !named.iter().any(|folder| is_own(folder)) {
        return None;
    }
    let mut older: Vec<PathBuf> = Vec::new();
    for folder in named {
        if folder.join(DAEMON).is_file()
            && !is_own(&folder)
            && !older.iter().any(|had| same_text(had, &folder))
        {
            older.push(folder);
        }
    }
    Some(older)
}

/// Is `file` a program or a library (`MZ`)? One that cannot be read counts.
fn is_a_program(file: &Path) -> bool {
    use std::io::Read as _;
    let mut start = [0u8; 2];
    match std::fs::File::open(file).and_then(|mut f| f.read_exact(&mut start)) {
        Ok(()) => start == *b"MZ",
        Err(e) => e.kind() != std::io::ErrorKind::UnexpectedEof,
    }
}

fn look(machine: &impl Machine, held: &HeldPath) -> Look {
    let folder = held.path();
    let ours = |name: &str| machine.signed_by_us(&folder.join(name));
    let listed = match held.entries() {
        Ok(listed) => listed,
        Err(refused) => return Look::Leave(refused.to_string()),
    };
    let has = |name: &str| {
        listed
            .iter()
            .any(|e| !e.is_dir && !e.is_link && e.name.eq_ignore_ascii_case(name))
    };
    if !ours(DAEMON) || (has("roomler.exe") && !ours("roomler.exe")) {
        return Look::Leave("its programs do not carry our signature".into());
    }
    match machine.task_runs() {
        Err(why) => return Look::Leave(format!("the account's task could not be read: {why}")),
        Ok(runs) => {
            let from_here = |program: &String| {
                crate::appdirs::in_folder(Path::new(program.trim_matches('"')), folder)
            };
            if runs.iter().any(from_here) {
                return Look::Leave("the account's task still starts Roomler from it".into());
            }
        }
    }
    match machine.others_in(folder) {
        Err(why) => return Look::Leave(why.into()),
        Ok(Some(Other::Machine)) => {
            return Look::Leave("the per-machine package is in it".into());
        }
        Ok(Some(Other::Account)) => return Look::EntryOnly,
        Ok(None) => {}
    }
    let a_library = |name: &str| LIBRARIES.iter().any(|own| own.eq_ignore_ascii_case(name));
    let somebody_elses = listed.iter().any(|e| {
        let file = folder.join(&e.name);
        !e.is_dir && !a_library(&e.name) && is_a_program(&file) && !machine.signed_by_us(&file)
    });
    let names_us = |name: &str| {
        let text = held.read_file(name, 1 << 20);
        matches!(text, Ok(Some(text)) if text.windows(7).any(|w| w == b"Roomler"))
    };
    let texts = TEXTS.into_iter().filter(|name| has(name) && names_us(name));
    let libraries = LIBRARIES
        .into_iter()
        .filter(|name| has(name) && !somebody_elses);
    let programs = PROGRAMS.into_iter().filter(|name| has(name) && ours(name));
    Look::Clean(texts.chain(libraries).chain(programs).collect())
}

/// Has something the file open, or is it a running program? Then a write to it is
/// refused (`ERROR_SHARING_VIOLATION`), as it is on one this account may not
/// change.
fn held_by_something(file: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(file)
        .is_err()
}

/// `folder`, held by handle from its drive down, and the folder above it.
fn hold(folder: &Path) -> Result<Option<(HeldPath, HeldPath)>, String> {
    let drive: PathBuf = folder.components().take(2).collect();
    crate::install_cleanup::hold_with_parent(&drive, folder).map_err(|refused| refused.to_string())
}

/// One folder: its line for the log, and whether its entry goes (`Some(false)`),
/// moves to the end (`Some(true)`) or stays (`None`).
fn clean(machine: &impl Machine, folder: &Path) -> (String, Option<bool>) {
    let shown = folder.display();
    let left = |why: &dyn std::fmt::Display| format!("{shown} is left as it is: {why}");
    let (above, held) = match hold(folder) {
        Ok(Some(held)) => held,
        Ok(None) => return (left(&"it is not there"), None),
        Err(refused) => return (left(&refused), None),
    };
    let files = match look(machine, &held) {
        Look::Leave(why) => return (left(&why), None),
        Look::EntryOnly => {
            let why = "is out of PATH; its files stay, as another account may use them";
            return (format!("{shown} {why}"), Some(false));
        }
        Look::Clean(files) => files,
    };
    if let Some(open) = files.iter().find(|f| held_by_something(&folder.join(f))) {
        let why = format!("{open} in it cannot be deleted now; the next update looks again");
        return (left(&why), Some(true));
    }
    for (gone, file) in files.iter().enumerate() {
        if let Err(refused) = held.remove_file(file) {
            let why = format!(
                "{shown}: {gone} of {} files deleted: {refused}",
                files.len()
            );
            return (why, Some(true));
        }
    }
    drop(held);
    let name = folder.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let rest = match above.remove_empty_dir(name) {
        Ok(true) => "and the folder".to_string(),
        Ok(false) => "; what else is in the folder stays".to_string(),
        Err(refused) => format!("; the folder stays: {}", refused.why),
    };
    let sep = if rest.starts_with(';') { "" } else { " " };
    let what = format!("{shown}: deleted {}{sep}{rest}", files.join(", "));
    (what, Some(false))
}

/// The step, for the package in `own`. Its lines are for the log.
fn clean_older_folders(machine: &mut impl Machine, own: &Path) -> Vec<String> {
    let path = match machine.user_path() {
        Ok(path) => path,
        Err(why) => return vec![format!("the account's PATH could not be read: {why}")],
    };
    let Some(older) = older_folders(&path, own) else {
        return vec!["the account's PATH does not name this package yet".into()];
    };
    let mut lines = Vec::new();
    for folder in older {
        let (line, entry) = clean(machine, &folder);
        lines.push(line);
        let Some(at_the_end) = entry else { continue };
        // Read again: the files took a moment, and PATH is everybody's.
        let written = machine.user_path().and_then(|path| {
            let new = without(&path, &folder, at_the_end);
            if new == path {
                Ok(())
            } else {
                machine.write_user_path(&new)
            }
        });
        if let Err(why) = written {
            lines.push(format!("PATH keeps {}: {why}", folder.display()));
        }
    }
    lines
}

/// `roomlerd clean-old-folder`, the per-user MSI's last step.
pub fn run() -> String {
    let own = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.to_path_buf()));
    let package = crate::updater::install_dir_with_name(
        crate::updater::WindowsInstallFlavour::PerUser,
        crate::updater::INSTALL_FOLDER_NAME,
    );
    let lines = match (own, package) {
        (Some(own), Some(package)) if crate::install_cleanup::same_dir(&own, &package) => {
            clean_older_folders(&mut live::Live, &own)
        }
        _ => vec!["not run from this account's per-user package".into()],
    };
    if lines.is_empty() {
        "clean-old-folder: PATH names no older one".into()
    } else {
        format!("clean-old-folder: {}", lines.join("; "))
    }
}

/// This device.
mod live {
    use super::{Machine, Other, UserPath};
    use std::path::Path;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    pub(super) struct Live;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn os_error(code: u32) -> String {
        std::io::Error::from_raw_os_error(code as i32).to_string()
    }

    impl Machine for Live {
        fn user_path(&self) -> Result<UserPath, String> {
            let (key, value) = (wide("Environment"), wide("Path"));
            // More than the 32,767 characters an environment variable can have.
            let mut buf = vec![0u16; 65_536];
            let mut bytes = std::mem::size_of_val(buf.as_slice()) as u32;
            let mut kind = 0u32;
            // SAFETY: NUL-terminated names, a buffer with its size in bytes and
            // an out-parameter for the type, all alive for the call.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                    &mut kind,
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(os_error(status));
            }
            buf.truncate(bytes as usize / 2);
            let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
            buf.truncate(end);
            Ok(UserPath { kind, text: buf })
        }

        fn write_user_path(&mut self, path: &UserPath) -> Result<(), String> {
            if path.kind != REG_SZ && path.kind != REG_EXPAND_SZ {
                return Err("the value is no text".into());
            }
            let (key, value) = (wide("Environment"), wide("Path"));
            let text: Vec<u16> = path.text.iter().copied().chain([0]).collect();
            // SAFETY: as above; `text` has its NUL and outlives the call.
            let status = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    path.kind,
                    text.as_ptr().cast(),
                    std::mem::size_of_val(text.as_slice()) as u32,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(os_error(status));
            }
            // Explorer takes the new PATH for the windows it opens from here on,
            // as it does for the entry Windows Installer writes.
            let mut answer = 0usize;
            // SAFETY: `key` is the NUL-terminated text the message carries, and
            // it outlives the call, which waits for the answers.
            unsafe {
                SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    0,
                    key.as_ptr() as isize,
                    SMTO_ABORTIFHUNG,
                    1000,
                    &mut answer,
                );
            }
            Ok(())
        }

        fn signed_by_us(&self, file: &Path) -> bool {
            use crate::code_signature::{EXPECTED_PUBLISHER, verify_open_publisher};
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(file)
                .is_ok_and(|open| verify_open_publisher(&open, file, EXPECTED_PUBLISHER).is_ok())
        }

        fn task_runs(&self) -> Result<Vec<String>, String> {
            crate::service::autostart_runs().map_err(|e| format!("{e:#}"))
        }

        fn others_in(&self, folder: &Path) -> Result<Option<Other>, &'static str> {
            let sid = crate::win_token::own_user_sid().ok_or("this account's SID is not known")?;
            let profile = crate::appdirs::profile_of_account(&sid);
            crate::install_detect::others_in_folder(&sid, profile.as_deref(), folder)
        }
    }
}

#[cfg(test)]
#[path = "old_folder_tests.rs"]
mod tests;
