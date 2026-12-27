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
//! show itself: its `roomlerd.exe` carries our publisher's signature and is of a
//! release that took a folder, and its `roomler.exe`, when it has one, is signed
//! by us too.
//!
//! ## What is deleted
//!
//! The package's own nine files, and the folder when nothing else is in it
//! ([`PROGRAMS`], [`LIBRARIES`], [`TEXTS`]). A program goes only with our
//! signature on it, a text only with the package's own words in it, and a library
//! only when nothing in the folder can be a program of somebody else's that needs
//! it ([`can_be_a_program`]). Each is deleted through a handle of the folder,
//! held from the drive down without following a link (`HeldPath`). Everything
//! else stays, and so does the desktop app: the daemon fetched it (`companion`),
//! not the package, and it can be running. It holds none of the nine, since it is
//! linked without the runtime libraries.
//!
//! The entry in `PATH` goes last. Where something that can be a program of
//! somebody else's stays in the folder, the entry stays too, behind the new one:
//! it is what the person starts that program by.
//!
//! No file but the package's own and the desktop app is ever opened. The person's
//! are judged by their names.
//!
//! ## When nothing is touched
//!
//! - this process does not run from the account's one per-user folder, or `PATH`
//!   does not name that folder yet;
//! - the account's task still runs a program from the old folder: its
//!   registration was refused, and the old daemon is the one the device has;
//! - the per-machine package is in the folder;
//! - its `roomlerd.exe` is of a release whose package takes no folder: then
//!   somebody copied it there;
//! - a program or a text of the package in it is open in another program when the
//!   step reads it, so whose it is cannot be said;
//! - the folder is a link, lies behind one, or is not on a fixed disk: that is
//!   decided without following anything, and such an entry is no candidate;
//! - any of the above could not be read.
//!
//! Another account can have its own per-user Roomler in the same folder, and
//! Windows Installer does not say where. Then the files stay, and the entry goes
//! behind the new one (`install_detect::others_in_folder`).
//!
//! A file that something has open keeps all of them: a half-empty folder would
//! be no proof of itself the next time. The entry is at the end of `PATH` by then,
//! before the first file goes, so a new window starts the new version whatever
//! comes of the files, and the next update looks again.
//!
//! ## When it runs, and for how long
//!
//! After the commit (`CleanOldFolder` in `wix/main.wxs`, `Execute='commit'`). A
//! failed update never reaches it, so it leaves the old version whole (#3292).
//!
//! Our program never waits long for another program that has a file open: it asks
//! for what it reads for [`ASKS_FOR`], and then the file is in use. The step has
//! [`BOUND`], and its launcher a bound of its own that is a little longer
//! (`ends::OLD_FOLDER_BOUND` in `roomlerdw`).

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use roomler_node_core::machine_tree::{HeldEntry, HeldPath, Why};
use roomler_node_core::no_wait::{self, Deadline, Held};

use crate::install_detect::{Other, took_a_folder};

/// How long the whole step may take. It takes a quarter of a second, and once took
/// six (both on CI's Windows). Ten times that is for a slow disk and a scanner that
/// reads the three programs with it. A step that is cut short leaves the rest to the
/// next update. Cut between the last file and the entry, it leaves an entry for a
/// folder without our programs, which no update looks at again and which starts
/// nothing.
pub const BOUND: Duration = Duration::from_secs(60);

/// How long the step asks for the programs it reads while another program has one of
/// them open, all together. After that each is asked for once.
const ASKS_FOR: Duration = Duration::from_secs(5);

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
/// Its texts, each with words of its own. The person can have a file by either
/// name, and it can speak of Roomler. The README has had these words for as long as
/// a package has had a `roomlerd.exe` with our signature (0.3.0-rc.453), the licence
/// since 0.4.18. An older one does not name Roomler, and stays.
const TEXTS: [(&str, &str); 2] = [
    (
        "LICENSE.txt",
        "Roomler is distributed under a split licence",
    ),
    (
        "README.txt",
        "This installer placed the daemon `roomlerd.exe`",
    ),
];
/// The desktop app, which the daemon fetches beside itself, and the note of its
/// version.
const DESKTOP_APP: &str = "roomler-desktop.exe";
const DESKTOP_APP_VERSION: &str = "roomler-desktop.exe.version";
/// The endings of files that Windows starts no program from. A shortcut (`lnk`) is
/// none of them: in a folder of `PATH` it is started by its name.
const NO_PROGRAM: [&str; 23] = [
    "bmp", "cfg", "conf", "csv", "doc", "docx", "gif", "ini", "jpeg", "jpg", "json", "log", "md",
    "pdf", "png", "rtf", "toml", "txt", "url", "xls", "xlsx", "xml", "zip",
];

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
    /// Does the file carry our publisher's signature? `Err`: another program has it
    /// open, so that is not known.
    fn signed_by_us(&self, file: &Path) -> Result<bool, Held>;
    /// The version a program states of itself. `Err`: as above.
    fn version_of(&self, program: &Path) -> Result<Option<String>, Held>;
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
    /// Its files stay, as another account may use them. Its entry goes behind the
    /// new one.
    EntryOnly,
    /// What is in it.
    Clean {
        /// The files of the package.
        files: Vec<&'static str>,
        /// Can something else in it be a program? Then the entry stays, behind the
        /// new one: the person starts it from there.
        others: bool,
    },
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
///
/// Every entry is somebody's, so none is followed: each folder is opened from the
/// drive down, and one that is a link, or lies behind one, is no candidate. What it
/// points to can be a shared folder that takes a minute to say it is not there.
fn older_folders(path: &UserPath, own: &Path) -> Option<Vec<PathBuf>> {
    // A folder's number is its volume's own, so the drive counts with it.
    let number = |folder: &Path| {
        let drive = folder
            .to_string_lossy()
            .chars()
            .next()?
            .to_ascii_uppercase();
        Some((drive, hold(folder).ok()??.1.id().ok()?))
    };
    let own_number = number(own);
    let mut own_is_named = false;
    let mut older: Vec<PathBuf> = Vec::new();
    for folder in entries(&path.text).filter_map(written_by_the_installer) {
        if same_text(&folder, own) {
            own_is_named = true;
            continue;
        }
        if older.iter().any(|had| same_text(had, &folder)) || !on_a_fixed_disk(&folder) {
            continue;
        }
        let Some(this) = number(&folder) else {
            continue;
        };
        // This package's own by another name: its folder, or one above it, is a link.
        // (A short name, `PROGRA~1`, does not get here: `hold` refuses it.)
        if own_number == Some(this) || crate::install_cleanup::same_dir(&folder, own) {
            own_is_named = true;
        } else if std::fs::symlink_metadata(folder.join(DAEMON)).is_ok_and(|file| file.is_file()) {
            older.push(folder);
        }
    }
    own_is_named.then_some(older)
}

/// Can this file be a program of somebody else's, which finds the package's
/// libraries beside itself, and which the person starts by the folder's entry in
/// `PATH`? By the name alone: the person's files are not opened.
///
/// It errs towards yes. A name whose ending is not on the list counts, and so does
/// a link and a file whose content is not on this disk: then the libraries stay,
/// four files that nothing starts, and the entry, behind the new one. A program
/// under a document's name counts as no: Windows starts none from there, and
/// another program that did would find these four missing.
fn can_be_a_program(entry: &HeldEntry) -> bool {
    let ending = entry.name.rsplit_once('.').map(|(_, ending)| ending);
    let harmless = ending.is_some_and(|ending| {
        NO_PROGRAM.iter().any(|e| e.eq_ignore_ascii_case(ending))
            || entry.name.eq_ignore_ascii_case(DESKTOP_APP_VERSION)
    });
    !entry.is_dir && (entry.is_link || !entry.is_here || !harmless)
}

/// The file `name` of the package is open in another program, so the folder has not
/// proved itself: nothing of it is touched, nor its entry.
fn in_use(name: &str) -> Look {
    Look::Leave(format!(
        "another program has {name} open; its entry in PATH was not moved, so a new window \
         can still start the old version; the next update looks again"
    ))
}

fn look(machine: &impl Machine, held: &HeldPath) -> Look {
    let folder = held.path();
    let listed = match held.entries() {
        Ok(listed) => listed,
        Err(refused) => return Look::Leave(refused.to_string()),
    };
    // A file of the package, on this disk: the only ones that are opened.
    let has = |name: &str| {
        listed
            .iter()
            .any(|e| !e.is_dir && !e.is_link && e.is_here && e.name.eq_ignore_ascii_case(name))
    };
    let is_one_of = |name: &str, names: &[&str]| names.iter().any(|n| n.eq_ignore_ascii_case(name));
    let mut ours: Vec<&'static str> = Vec::new();
    for name in PROGRAMS.into_iter().chain([DESKTOP_APP]).filter(|n| has(n)) {
        match machine.signed_by_us(&folder.join(name)) {
            Ok(true) => ours.push(name),
            Ok(false) => {}
            Err(Held) => return in_use(name),
        }
    }
    let cli_is_there = listed.iter().any(|e| is_one_of(&e.name, &["roomler.exe"]));
    if !ours.contains(&DAEMON) || (cli_is_there && !ours.contains(&"roomler.exe")) {
        return Look::Leave("its programs do not carry our signature".into());
    }
    let Ok(version) = machine.version_of(&folder.join(DAEMON)) else {
        return in_use(DAEMON);
    };
    match version.as_deref().and_then(took_a_folder) {
        Some(true) => {}
        Some(false) => {
            let why = "its roomlerd.exe is of a release whose package takes no folder, so \
                       somebody copied it there";
            return Look::Leave(why.into());
        }
        None => return Look::Leave("the version of its roomlerd.exe could not be read".into()),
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
    let others = listed.iter().any(|e| {
        !is_one_of(&e.name, &LIBRARIES) && !is_one_of(&e.name, &ours) && can_be_a_program(e)
    });
    let mut texts = Vec::new();
    for (name, words) in TEXTS.into_iter().filter(|(name, _)| has(name)) {
        let says = |text: &[u8]| text.windows(words.len()).any(|w| w == words.as_bytes());
        match held.read_file(name, 1 << 20) {
            Ok(Some(text)) if says(&text) => texts.push(name),
            Err(refused) if matches!(refused.why, Why::Held) => return in_use(name),
            _ => {}
        }
    }
    let libraries = LIBRARIES.into_iter().filter(|name| has(name) && !others);
    let programs = PROGRAMS.into_iter().filter(|name| ours.contains(name));
    Look::Clean {
        files: texts.into_iter().chain(libraries).chain(programs).collect(),
        others,
    }
}

/// Has something the file open, or is it a running program? Then a write to it is
/// refused (`ERROR_SHARING_VIOLATION`), as it is on one this account may not
/// change. First the look of #5132, which says nothing of a running program. Neither
/// waits.
fn held_by_something(file: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_WRITE;
    crate::held_files::is_held(file)
        || no_wait::open_itself(file, FILE_GENERIC_WRITE, Deadline::one_ask()).is_err()
}

/// `folder`, held by handle from its drive down, and the folder above it.
fn hold(folder: &Path) -> Result<Option<(HeldPath, HeldPath)>, String> {
    let drive: PathBuf = folder.components().take(2).collect();
    crate::install_cleanup::hold_with_parent(&drive, folder).map_err(|refused| refused.to_string())
}

/// Take the folder's entry out of `PATH`, or put it behind every other
/// (`at_the_end`). `PATH` is everybody's, so it is read again each time.
fn put_entry(machine: &mut impl Machine, folder: &Path, at_the_end: bool) -> Result<(), String> {
    let path = machine.user_path()?;
    let new = without(&path, folder, at_the_end);
    if new == path {
        return Ok(());
    }
    machine.write_user_path(&new)
}

/// One folder: its line for the log, and whether its entry goes too.
fn clean(machine: &mut impl Machine, folder: &Path, say: &mut dyn FnMut(Said)) -> (String, bool) {
    let shown = folder.display();
    let left = |why: &dyn std::fmt::Display| format!("{shown} is left as it is: {why}");
    let (above, held) = match hold(folder) {
        Ok(Some(held)) => held,
        Ok(None) => return (left(&"it is not there"), false),
        Err(refused) => return (left(&refused), false),
    };
    let found = look(machine, &held);
    if let Look::Leave(why) = found {
        return (left(&why), false);
    }
    // Before the first file goes: the step can be cut short from here on, and a new
    // window may not start what is left of the old version.
    let entry = match put_entry(machine, folder, true) {
        Ok(()) => {
            say(Said::Behind);
            "; its entry is behind the new one in PATH".to_string()
        }
        Err(why) => format!("; its entry stays where it is in PATH: {why}"),
    };
    let Look::Clean { files, others } = found else {
        let why = "its files stay, as another account may use them";
        return (format!("{shown}: {why}{entry}"), false);
    };
    if let Some(open) = files.iter().find(|f| held_by_something(&folder.join(f))) {
        let why = format!("{open} in it cannot be deleted now; the next update looks again");
        return (left(&(why + &entry)), false);
    }
    for (gone, file) in files.iter().enumerate() {
        if let Err(refused) = held.remove_file(file) {
            let why = format!(
                "{shown}: {gone} of {} files deleted: {refused}{entry}",
                files.len()
            );
            return (why, false);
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
    if others {
        return (what + &entry, false);
    }
    (what, true)
}

/// What the step says while it is at work.
enum Said {
    /// It turns to this folder.
    At(PathBuf),
    /// This folder's entry is behind the new one in `PATH` from here on.
    Behind,
    /// A line for the log.
    Line(String),
}

/// The step, for the package in `own`.
fn clean_older_folders(machine: &mut impl Machine, own: &Path, say: &mut dyn FnMut(Said)) {
    let path = match machine.user_path() {
        Ok(path) => path,
        Err(why) => {
            let why = format!("the account's PATH could not be read: {why}");
            return say(Said::Line(why));
        }
    };
    let Some(older) = older_folders(&path, own) else {
        let why = "the account's PATH does not name this package yet";
        return say(Said::Line(why.into()));
    };
    for folder in older {
        say(Said::At(folder.clone()));
        let (line, entry_goes) = clean(machine, &folder, say);
        say(Said::Line(line));
        if entry_goes && let Err(why) = put_entry(machine, &folder, false) {
            let why = format!("PATH keeps {}: {why}", folder.display());
            say(Said::Line(why));
        }
    }
}

/// The lines of `work`, for at most `bound`. It runs on a thread of its own, which
/// is left behind when the time is up and ends with the process.
fn within(
    bound: Duration,
    work: impl FnOnce(&mut dyn FnMut(Said)) + Send + 'static,
) -> Vec<String> {
    let (tell, told) = mpsc::channel();
    let until = Instant::now() + bound;
    let work = std::thread::spawn(move || {
        work(&mut |said| {
            let _ = tell.send(said);
        });
    });
    let (mut lines, mut at, mut entry) = (Vec::new(), "PATH's folders".to_string(), "");
    loop {
        match told.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Said::At(folder)) => {
                at = folder.display().to_string();
                entry = "; its entry in PATH was not moved, so a new window can still start \
                         the old version";
            }
            Ok(Said::Behind) => entry = "; its entry is behind the new one in PATH",
            Ok(Said::Line(line)) => lines.push(line),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let why = "another program has a file open, or the disk is slow";
                let secs = bound.as_secs();
                lines.push(format!(
                    "{at}: not done within {secs} s: {why}{entry}; the next update looks again"
                ));
                return lines;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if work.join().is_err() {
                    lines.push(format!(
                        "{at}: the step failed; the next update looks again"
                    ));
                }
                return lines;
            }
        }
    }
}

/// `roomlerd clean-old-folder`, the per-user MSI's last step.
pub fn run() -> String {
    let lines = within(BOUND, |say| {
        let own = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.to_path_buf()));
        let package = crate::updater::install_dir_with_name(
            crate::updater::WindowsInstallFlavour::PerUser,
            crate::updater::INSTALL_FOLDER_NAME,
        );
        match (own, package) {
            (Some(own), Some(package)) if crate::install_cleanup::same_dir(&own, &package) => {
                let mut device = live::Live {
                    until: Deadline::after(ASKS_FOR),
                };
                clean_older_folders(&mut device, &own, say);
            }
            _ => say(Said::Line(
                "not run from this account's per-user package".into(),
            )),
        }
    });
    if lines.is_empty() {
        "clean-old-folder: PATH names no older one".into()
    } else {
        format!("clean-old-folder: {}", lines.join("; "))
    }
}

/// This device.
mod live {
    use super::{Deadline, Held, Machine, Other, UserPath, no_wait};
    use std::path::Path;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    pub(super) struct Live {
        /// Until when it asks for a program that another program has open.
        pub(super) until: Deadline,
    }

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

        fn signed_by_us(&self, file: &Path) -> Result<bool, Held> {
            use crate::code_signature::{EXPECTED_PUBLISHER, verify_open_publisher};
            use no_wait::{For, Twice};
            use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
            // Open twice for as long as it is read.
            match no_wait::open_itself(file, FILE_GENERIC_READ, self.until)
                .and_then(|open| Twice::of(open, For::Read, self.until))
            {
                Ok(open) => Ok(verify_open_publisher(&open, file, EXPECTED_PUBLISHER).is_ok()),
                Err(e) if no_wait::is_held(&e) => Err(Held),
                Err(_) => Ok(false),
            }
        }

        fn version_of(&self, program: &Path) -> Result<Option<String>, Held> {
            match crate::companion::exe_version(program, self.until) {
                Err(e) if no_wait::is_held(&e) => Err(Held),
                told => Ok(told.unwrap_or_default()),
            }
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
