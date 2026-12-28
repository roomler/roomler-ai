// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5330 — the older package's folder: which one is ours, what goes and what
//! stays. The folders are real ones below a temporary folder; the account's
//! `PATH`, the signatures, the task and Windows Installer's records are a list.

use super::*;
use std::sync::{Arc, Mutex};

const SZ: u32 = 1;
const EXPAND_SZ: u32 = 2;
const PACKAGE: [&str; 9] = [
    "roomlerd.exe",
    "roomlerdw.exe",
    "roomler.exe",
    "LICENSE.txt",
    "README.txt",
    "wintun.dll",
    "msvcp140.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
];

struct Device {
    path: UserPath,
    /// `Some`: PATH cannot be written, and why.
    path_closed: Option<String>,
    unsigned: Vec<PathBuf>,
    task: Result<Vec<String>, String>,
    others: Result<Option<Other>, &'static str>,
    /// Every text that was written to PATH.
    written: Arc<Mutex<Vec<String>>>,
}

impl Machine for Device {
    fn user_path(&self) -> Result<UserPath, String> {
        Ok(self.path.clone())
    }
    fn write_user_path(&mut self, path: &UserPath) -> Result<(), String> {
        if let Some(why) = &self.path_closed {
            return Err(why.clone());
        }
        self.written.lock().unwrap().push(text(path));
        self.path = path.clone();
        Ok(())
    }
    /// Ours is what is written as ours, but for the files listed.
    fn signed_by_us(&self, file: &Path) -> Result<bool, Held> {
        let listed = self.unsigned.iter().any(|f| f == file);
        Ok(!listed && read(file)?.is_some_and(|text| text.starts_with("MZ ours")))
    }
    /// What stands behind that is the version, and a program can have none.
    fn version_of(&self, program: &Path) -> Result<Option<String>, Held> {
        let version = |text: String| Some(text.strip_prefix("MZ ours ")?.to_string());
        Ok(read(program)?.and_then(version))
    }
    fn task_runs(&self) -> Result<Vec<String>, String> {
        self.task.clone()
    }
    fn others_in(&self, _: &Path) -> Result<Option<Other>, &'static str> {
        self.others
    }
}

/// A file's text, asked for as the device itself asks.
fn read(file: &Path) -> Result<Option<String>, Held> {
    match no_wait::read_to_string(file, Deadline::for_a_start()) {
        Err(e) if no_wait::is_held(&e) => Err(Held),
        text => Ok(text.ok()),
    }
}

fn path(text: &str) -> UserPath {
    UserPath {
        kind: EXPAND_SZ,
        text: text.encode_utf16().collect(),
    }
}

fn text(path: &UserPath) -> String {
    String::from_utf16(&path.text).unwrap()
}

/// A temporary folder by its long name: `%TEMP%` can have a short one in it.
fn temp() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let long = root.path().canonicalize().unwrap();
    let long = PathBuf::from(long.to_str().unwrap().trim_start_matches(r"\\?\"));
    (root, long)
}

/// The files of the package of `version` in `folder`.
fn install(folder: &Path, version: &str) {
    std::fs::create_dir_all(folder).unwrap();
    for name in PACKAGE {
        let body = match name {
            "LICENSE.txt" => "Roomler is distributed under a split licence.".into(),
            "README.txt" => "Roomler\n\nThis installer placed the daemon `roomlerd.exe` at:".into(),
            _ if name.ends_with(".exe") => format!("MZ ours {version}"),
            _ => "MZ theirs".into(),
        };
        std::fs::write(folder.join(name), body).unwrap();
    }
}

fn entry(folder: &Path) -> String {
    format!("{}\\", folder.display())
}

/// The names in `folder`, sorted, and none when it is not there.
fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map(|dir| {
            dir.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The new package in its own folder, the old one in another, and both in PATH,
/// the old one first.
struct Case {
    _root: tempfile::TempDir,
    root: PathBuf,
    own: PathBuf,
    old: PathBuf,
    device: Device,
}

fn case() -> Case {
    let (guard, root) = temp();
    let (own, old) = (
        root.join(r"Programs\Roomler"),
        root.join(r"chosen\Стара Roomler"),
    );
    install(&own, "0.4.263");
    install(&old, "0.4.261");
    let device = Device {
        path: path(&format!(
            r"%USERPROFILE%\bin;{};C:\Tools\;{}",
            entry(&old),
            entry(&own)
        )),
        path_closed: None,
        unsigned: Vec::new(),
        task: Ok(vec![own.join("roomlerdw.exe").display().to_string()]),
        others: Ok(None),
        written: Arc::default(),
    };
    Case {
        _root: guard,
        root,
        own,
        old,
        device,
    }
}

impl Case {
    fn run(&mut self) -> String {
        let mut lines = Vec::new();
        clean_older_folders(&mut self.device, &self.own, &mut |said| {
            if let Said::Line(line) = said {
                lines.push(line);
            }
        });
        lines.join("; ")
    }
    fn writes(&self) -> usize {
        self.device.written.lock().unwrap().len()
    }
    fn left(&self) -> Vec<String> {
        names_in(&self.old)
    }
    fn path_is(&self, want: &[&str], line: &str) {
        assert_eq!(text(&self.device.path), want.join(";"), "{line}");
    }
    /// The new package is whole, whatever else happened.
    fn own_is_whole(&self) {
        for name in PACKAGE {
            assert!(self.own.join(name).is_file(), "{name}");
        }
    }
    /// Nothing at all changed.
    fn untouched(&mut self, why: &str) {
        let before = (self.left(), self.device.path.clone());
        let line = self.run();
        assert!(line.contains(why), "{line}");
        assert_eq!((self.left(), self.device.path.clone()), before, "{line}");
        assert_eq!(self.writes(), 0, "{line}");
        self.own_is_whole();
    }
}

#[test]
fn the_older_package_and_its_entry_go() {
    let mut case = case();
    let line = case.run();
    assert!(!case.old.exists(), "{line}");
    assert!(line.contains("and the folder"), "{line}");
    let own = entry(&case.own);
    case.path_is(&[r"%USERPROFILE%\bin", r"C:\Tools\", &own], &line);
    assert_eq!(case.device.path.kind, EXPAND_SZ);
    case.own_is_whole();
    // Behind the new one first, and out of PATH once the files are gone.
    let behind = format!(r"%USERPROFILE%\bin;C:\Tools\;{own};{}", entry(&case.old));
    assert_eq!(
        *case.device.written.lock().unwrap(),
        [behind, text(&case.device.path)]
    );
    // The next update finds nothing, and writes nothing.
    assert_eq!(case.run(), "");
    assert_eq!(case.writes(), 2);
}

#[test]
fn two_older_folders_go_in_one_update_and_a_type_stays() {
    let mut case = case();
    let second = case.root.join("second");
    install(&second, "0.3.0-rc.453");
    case.device.path = UserPath {
        kind: SZ,
        ..path(&format!(
            "{};{};{}",
            entry(&second),
            entry(&case.own),
            entry(&case.old).to_uppercase()
        ))
    };
    let line = case.run();
    assert!(!case.old.exists() && !second.exists(), "{line}");
    let own = entry(&case.own);
    case.path_is(&[&own], &line);
    assert_eq!(case.device.path.kind, SZ);
}

#[test]
fn what_the_package_did_not_put_there_stays() {
    let mut case = case();
    std::fs::write(case.old.join("notes.txt"), "mine").unwrap();
    std::fs::write(case.old.join("roomler-desktop.exe"), "MZ ours too").unwrap();
    std::fs::create_dir(case.old.join("sub")).unwrap();
    std::fs::write(case.old.join(r"sub\roomlerd.exe"), "MZ ours").unwrap();
    let line = case.run();
    assert_eq!(case.left(), ["notes.txt", "roomler-desktop.exe", "sub"]);
    assert!(case.old.join(r"sub\roomlerd.exe").is_file());
    assert!(line.contains("what else is in the folder stays"), "{line}");
    let own = entry(&case.own);
    case.path_is(&[r"%USERPROFILE%\bin", r"C:\Tools\", &own], &line);
}

/// A name of ours is not enough: another maker's program, which the libraries
/// then stay for, or a person's own text.
#[test]
fn a_file_with_one_of_our_names_that_is_not_ours_stays() {
    let mut case = case();
    let mine = [
        ("README.txt", "How my tools work, and Roomler with them."),
        ("LICENSE.txt", "My own licence. Not Roomler's."),
        ("roomlerdw.exe", "MZ somebody else's"),
    ];
    for (name, text) in mine {
        std::fs::write(case.old.join(name), text).unwrap();
    }
    let line = case.run();
    let mut want: Vec<&str> = LIBRARIES.to_vec();
    want.extend(mine.map(|(name, _)| name));
    want.sort_unstable();
    assert_eq!(case.left(), want, "{line}");
}

/// Not opened, so not known: whatever is no document counts as such a program.
#[test]
fn a_name_that_says_nothing_counts_as_somebody_elses_program() {
    let entry = |name: &str| HeldEntry {
        name: name.into(),
        id: roomler_node_core::machine_tree::FileId([0; 16]),
        is_dir: false,
        is_link: false,
        is_here: true,
        len: 2,
        modified_unix: 0,
    };
    for name in ["a.txt", "b.PDF", "x.exe.log", "roomler-desktop.exe.version"] {
        assert!(!can_be_a_program(&entry(name)), "{name}");
        // A link can be to anything, and one elsewhere is not looked into.
        let link = HeldEntry {
            is_link: true,
            ..entry(name)
        };
        let elsewhere = HeldEntry {
            is_here: false,
            ..entry(name)
        };
        assert!(can_be_a_program(&link) && can_be_a_program(&elsewhere));
    }
    for name in [
        "tool.exe",
        "a.dll",
        "a.scr",
        "a.com",
        "a.pyd",
        "a.ocx",
        "a.lnk",
        "a.txt.exe",
        "a.txt ",
        "txt",
        "",
        ".",
        "a.",
        "tool.exe.old",
        "a.version",
    ] {
        assert!(can_be_a_program(&entry(name)), "{name:?}");
    }
    let folder = HeldEntry {
        is_dir: true,
        ..entry("tools.exe")
    };
    assert!(!can_be_a_program(&folder));
}

/// A program of somebody else's in the folder can be what loads the libraries, and
/// the folder's entry in PATH is what the person starts it by. Both stay, the entry
/// as the last one, now and at every later update.
#[test]
fn somebody_elses_program_keeps_the_libraries_and_the_entry() {
    let mut case = case();
    std::fs::write(case.old.join("tool.exe"), "MZ somebody else's").unwrap();
    let mut want: Vec<&str> = LIBRARIES.to_vec();
    want.push("tool.exe");
    want.sort_unstable();
    let (own, old) = (entry(&case.own), entry(&case.old));
    let line = case.run();
    assert_eq!(case.left(), want, "{line}");
    case.path_is(&[r"%USERPROFILE%\bin", r"C:\Tools\", &own, &old], &line);
    assert!(line.contains("deleted LICENSE.txt"), "{line}");
    assert!(
        line.ends_with("its entry is behind the new one in PATH"),
        "{line}"
    );
    assert_eq!((case.run().as_str(), case.writes()), ("", 1));
    assert_eq!(case.left(), want);
}

#[test]
fn a_folder_that_does_not_prove_itself_is_left_whole() {
    for name in ["roomlerd.exe", "roomler.exe"] {
        let mut case = case();
        case.device.unsigned.push(case.old.join(name));
        case.untouched("do not carry our signature");
    }
}

/// The packages from 0.4.262 on take no folder, so a `roomlerd.exe` of theirs in one
/// is a copy that somebody made. One that does not say what it is can be the same.
#[test]
fn a_copy_of_a_later_release_is_left_whole() {
    let copy = "of a release whose package takes no folder";
    for (program, why) in [
        ("MZ ours 0.4.262", copy),
        ("MZ ours 0.4.263", copy),
        ("MZ ours 1.0.0", copy),
        (
            "MZ ours",
            "the version of its roomlerd.exe could not be read",
        ),
        (
            "MZ ours next",
            "the version of its roomlerd.exe could not be read",
        ),
    ] {
        let mut case = case();
        std::fs::write(case.old.join(DAEMON), program).unwrap();
        case.untouched(why);
    }
    // The oldest release whose programs are signed.
    let mut case = case();
    std::fs::write(case.old.join(DAEMON), "MZ ours 0.3.0-rc.453").unwrap();
    let line = case.run();
    assert!(!case.old.exists(), "{line}");
}

/// `roomler.exe` deleted by hand is the first thing a person tries.
#[test]
fn a_folder_without_its_cli_is_still_the_packages() {
    let mut case = case();
    std::fs::remove_file(case.old.join("roomler.exe")).unwrap();
    let line = case.run();
    assert!(!case.old.exists(), "{line}");
}

#[test]
fn an_entry_a_person_typed_is_not_the_packages() {
    let mut case = case();
    let own = entry(&case.own);
    case.device.path = path(&format!("{};{own}", case.old.display()));
    let line = case.run();
    assert_eq!((line.as_str(), case.left().len()), ("", PACKAGE.len()));
}

#[test]
fn nothing_goes_while_path_does_not_name_the_new_package() {
    let mut case = case();
    case.device.path = path(&entry(&case.old));
    case.untouched("does not name this package yet");
}

/// A refused registration leaves the old task, and with it the old daemon, which
/// is then the only one the device has.
#[test]
fn the_folder_the_task_runs_from_is_left_whole() {
    let mut case = case();
    let quoted = format!("\"{}\"", case.old.join("roomlerdw.exe").display());
    case.device.task = Ok(vec![quoted.to_uppercase()]);
    case.untouched("the account's task still starts Roomler from it");
    case.device.task = Err("refused".into());
    case.untouched("the account's task could not be read");
    // No task at all, or one of a folder with a longer name: neither is it.
    let longer = format!("{}2\\roomlerdw.exe", case.old.display());
    case.device.task = Ok(vec![longer]);
    let line = case.run();
    assert!(!case.old.exists(), "{line}");
}

#[test]
fn the_per_machine_packages_folder_is_left_whole() {
    let mut case = case();
    case.device.others = Ok(Some(Other::Machine));
    case.untouched("the per-machine package is in it");
    case.device.others = Err("no records");
    case.untouched("no records");
}

#[test]
fn a_folder_another_account_may_use_keeps_its_files() {
    let mut case = case();
    case.device.others = Ok(Some(Other::Account));
    let line = case.run();
    assert_eq!(case.left().len(), PACKAGE.len(), "{line}");
    assert!(line.contains("as another account may use them"), "{line}");
    let (own, old) = (entry(&case.own), entry(&case.old));
    case.path_is(&[r"%USERPROFILE%\bin", r"C:\Tools\", &own, &old], &line);
}

/// A file that is open keeps the whole folder, behind the new one, and the next
/// update finishes it.
#[test]
fn an_open_file_keeps_the_folder_for_the_next_update() {
    let mut case = case();
    let own = entry(&case.own);
    let old = entry(&case.old);
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 1;
        let _open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(case.old.join("vcruntime140.dll"))
            .unwrap();
        for _ in 0..2 {
            let line = case.run();
            assert!(line.contains("vcruntime140.dll in it cannot"), "{line}");
            assert_eq!(case.left().len(), PACKAGE.len(), "{line}");
            case.path_is(&[r"%USERPROFILE%\bin", r"C:\Tools\", &own, &old], &line);
        }
    }
    assert_eq!(case.writes(), 1);
    let line = case.run();
    assert!(!case.old.exists(), "{line}");
    case.path_is(&[r"%USERPROFILE%\bin", r"C:\Tools\", &own], &line);
}

#[test]
fn a_path_that_cannot_be_written_is_said() {
    let mut whole = case();
    whole.device.path_closed = Some("Access is denied".into());
    let line = whole.run();
    assert!(line.contains("PATH keeps"), "{line}");
    assert!(line.contains("Access is denied"), "{line}");
    // The same where the entry was to stay, but behind the new one.
    let mut shared = case();
    shared.device.path_closed = Some("Access is denied".into());
    shared.device.others = Ok(Some(Other::Account));
    let line = shared.run();
    let stays = "its entry stays where it is in PATH: Access is denied";
    assert!(line.ends_with(stays), "{line}");
}

fn junction(link: &Path, to: &Path) {
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, to])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
}

/// The new package's own folder can lie behind a link, as in a profile that was
/// moved to another disk, and PATH can name it by both names. By neither is it an
/// older one, whatever version its programs state.
#[test]
fn the_new_package_behind_a_link_is_whole() {
    let mut case = case();
    let link = case.root.join("link");
    junction(&link, case.own.parent().unwrap());
    let real = case.own.clone();
    install(&real, "0.4.261");
    case.own = link.join(real.file_name().unwrap());
    let launcher = case.own.join("roomlerdw.exe");
    case.device.task = Ok(vec![launcher.display().to_string()]);
    let both = format!("{};{}", entry(&real), entry(&case.own));
    case.device.path = path(&both);
    let line = case.run();
    case.own_is_whole();
    assert_eq!((line.as_str(), case.writes()), ("", 0));
    // The real name alone is this package's too, and the old folder goes.
    case.device.path = path(&format!("{};{}", entry(&case.old), entry(&real)));
    let line = case.run();
    case.own_is_whole();
    assert!(!case.old.exists(), "{line}");
    case.path_is(&[&entry(&real)], &line);
}

/// A drive that is not there is no fixed disk, nor is any that is not this
/// computer's own.
#[test]
fn only_a_fixed_disk_has_a_candidate() {
    let (_guard, here) = temp();
    assert!(on_a_fixed_disk(&here));
    let nowhere = ('A'..='Z')
        .rev()
        .map(|letter| PathBuf::from(format!(r"{letter}:\Tools\")))
        .find(|folder| !folder.ancestors().last().unwrap().exists());
    assert!(!on_a_fixed_disk(
        &nowhere.expect("a letter without a drive")
    ));
}

/// Through a junction the folder is somebody else's to choose, and can be on
/// another computer: it is no candidate, and nothing asks what is behind it.
#[test]
fn a_folder_behind_a_link_is_no_candidate() {
    let mut case = case();
    let link = case.root.join("link");
    junction(&link, case.old.parent().unwrap());
    let through = link.join(case.old.file_name().unwrap());
    case.device.path = path(&format!("{};{}", entry(&through), entry(&case.own)));
    let before = case.device.path.clone();
    assert_eq!(case.run(), "");
    assert_eq!(case.left().len(), PACKAGE.len());
    assert_eq!(case.device.path, before);
}

/// Another program that has a file open, until the drop.
struct Busy {
    reader: Option<std::fs::File>,
    asked: Box<Asked>,
}

/// What the call reads, and what Windows writes until the handle is closed.
#[repr(C)]
struct Asked {
    question: [u32; 3],
    answer: [u32; 6],
    overlapped: windows_sys::Win32::System::IO::OVERLAPPED,
}

impl Busy {
    /// The step comes no further when it reads the file, or when it deletes it.
    const READ: u32 = 7;
    const DELETED: u32 = 3;

    fn on(file: &Path, level: u32) -> Self {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        const FSCTL_REQUEST_OPLOCK: u32 = 0x0009_0240;
        const ERROR_IO_PENDING: i32 = 997;
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2 | 0x4)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(file)
            .unwrap();
        // SAFETY: plain data, for which zeroes are valid.
        let mut asked: Box<Asked> = Box::new(unsafe { std::mem::zeroed() });
        // The structure's version 1 and its length, the level, "a request".
        asked.question = [1 | 12 << 16, level, 1];
        let at = &raw mut *asked;
        // SAFETY: the handle is open for overlapped calls, and `asked` stays
        // where it is until the handle is closed.
        let done = unsafe {
            DeviceIoControl(
                reader.as_raw_handle().cast(),
                FSCTL_REQUEST_OPLOCK,
                (&raw const (*at).question).cast(),
                12,
                (&raw mut (*at).answer).cast(),
                24,
                std::ptr::null_mut(),
                &raw mut (*at).overlapped,
            )
        };
        let error = std::io::Error::last_os_error().raw_os_error();
        assert_eq!((done, error), (0, Some(ERROR_IO_PENDING)), "not granted");
        Self {
            reader: Some(reader),
            asked,
        }
    }

    /// Has somebody opened the file since?
    fn was_opened(&self) -> bool {
        const STATUS_PENDING: usize = 0x103;
        // SAFETY: Windows writes this word when it answers the request.
        unsafe { (&raw const self.asked.overlapped.Internal).read_volatile() != STATUS_PENDING }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        drop(self.reader.take());
        // Windows writes a last time then; the memory goes after that.
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The step on a thread of its own, or `None` when it is still at it after 10 s.
fn run_within(mut case: Case) -> Option<(Case, String)> {
    let (done, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let line = case.run();
        let _ = done.send((case, line));
    });
    answer.recv_timeout(std::time::Duration::from_secs(10)).ok()
}

/// The step with a bound of two seconds, and `name` open in another program: how
/// long it took, its line, what is left in the folder, and the texts written to PATH.
fn cut_short(name: &str, level: u32) -> (Duration, String, Vec<String>, Vec<String>) {
    let Case {
        _root,
        own,
        old,
        mut device,
        ..
    } = case();
    let _open = Busy::on(&old.join(name), level);
    let written = device.written.clone();
    let started = Instant::now();
    let line = within(Duration::from_secs(2), move |say| {
        clean_older_folders(&mut device, &own, say);
    });
    let took = started.elapsed();
    let written = written.lock().unwrap().clone();
    (took, line.join("; "), names_in(&old), written)
}

/// Our program never waits long for another program that has a file open: the step
/// ends well before its bound, with its line. Where a program or a text of the package
/// could not be read, the folder has not proved itself and nothing goes. Where the
/// step was at the files already, the entry is behind the new one, and `roomlerd.exe`
/// is there to prove the folder to the next update.
#[test]
fn a_file_open_elsewhere_ends_the_look_and_not_the_step() {
    for name in ["roomlerd.exe", "roomlerdw.exe", "README.txt"] {
        let (took, line, left, written) = cut_short(name, Busy::READ);
        assert!(took < Duration::from_secs(2), "{name}: {took:?}");
        assert!(line.contains("Стара Roomler"), "{line}");
        assert!(
            line.ends_with(&format!(
                "another program has {name} open; its entry in PATH was not moved, so a new \
                 window can still start the old version; the next update looks again"
            )),
            "{line}"
        );
        assert_eq!((left.len(), written.len()), (PACKAGE.len(), 0), "{line}");
    }

    let (took, line, left, written) = cut_short("msvcp140.dll", Busy::DELETED);
    assert!(took < Duration::from_secs(2), "{took:?}");
    assert!(line.contains("3 of 9 files deleted"), "{line}");
    assert!(
        line.contains("msvcp140.dll is open in another program"),
        "{line}"
    );
    assert!(
        line.ends_with("its entry is behind the new one in PATH"),
        "{line}"
    );
    assert!(left.iter().any(|name| name == DAEMON), "{left:?}");
    assert!(!left.iter().any(|name| name == "wintun.dll"), "{left:?}");
    assert_eq!(written.len(), 1, "{written:?}");
    assert!(written[0].ends_with("Стара Roomler\\"), "{written:?}");

    // The look before the first deletion never waits.
    let (took, line, left, written) = cut_short("wintun.dll", Busy::READ);
    assert!(took < Duration::from_secs(2), "{took:?}");
    assert!(
        line.contains("wintun.dll in it cannot be deleted now"),
        "{line}"
    );
    assert_eq!((left.len(), written.len()), (PACKAGE.len(), 1), "{line}");
}

/// The device's own reads do not wait either, and say so: a file that is in use is
/// neither unsigned nor without a version.
#[test]
fn a_program_in_use_is_told_from_one_that_is_not_ours() {
    use roomler_node_core::no_wait::test_support::{Holder, Kind, done_beside};
    type Told = (Result<bool, Held>, Result<Option<String>, Held>, bool);
    fn ask(file: &Path) -> Told {
        let device = live::Live {
            until: Deadline::for_a_start(),
        };
        let told = (device.signed_by_us(file), device.version_of(file));
        (told.0, told.1, held_by_something(file))
    }
    for kind in Kind::STOP_A_READ {
        let (_guard, folder) = temp();
        let file = folder.join(DAEMON);
        std::fs::write(&file, "MZ nobody's").unwrap();
        let holder = Holder::of(&file, kind);
        let later = Duration::from_secs(5);
        let held = file.clone();
        let told = done_beside(Some(&holder), later, move || ask(&held));
        assert_eq!(told, Some((Err(Held), Err(Held), true)), "{kind:?}");
        drop(holder);
        assert_eq!(ask(&file), (Ok(false), Ok(None), false), "{kind:?}");
        // Any other refusal is not "in use".
        std::fs::remove_file(&file).unwrap();
        let gone = ask(&file);
        assert_eq!((gone.0, gone.1), (Ok(false), Ok(None)), "{kind:?}");
    }
}

/// A step that does not end is left at its bound, with a line that says where it was
/// and where the entry is.
#[test]
fn a_step_that_does_not_end_is_left_at_its_bound() {
    let left = |at_the_files: bool| {
        let started = Instant::now();
        let lines = within(Duration::from_secs(1), move |say| {
            say(Said::Line("before".into()));
            say(Said::At("one".into()));
            if at_the_files {
                say(Said::Behind);
            }
            std::thread::sleep(Duration::from_secs(600));
        });
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].starts_with("one: not done within 1 s"),
            "{lines:?}"
        );
        assert!(
            lines[1].ends_with("the next update looks again"),
            "{lines:?}"
        );
        lines[1].clone()
    };
    let still = "its entry in PATH was not moved, so a new window can still start the old version";
    assert!(left(false).contains(still));
    assert!(left(true).contains("its entry is behind the new one in PATH"));
}

/// The step ends by itself: its lines, all of them, and at once.
#[test]
fn a_step_that_ends_is_not_waited_for() {
    let started = Instant::now();
    let lines = within(Duration::from_secs(600), |say| {
        say(Said::At("one".into()));
        say(Said::Line("first".into()));
        say(Said::Line("second".into()));
    });
    assert_eq!(lines, ["first", "second"]);
    let lines = within(Duration::from_secs(600), |say| {
        say(Said::At("one".into()));
        panic!("a fault of the step's own");
    });
    assert_eq!(lines, ["one: the step failed; the next update looks again"]);
    assert!(started.elapsed() < Duration::from_secs(60));
}

/// The launcher's bound is the longer one: the step's, and half a minute for its
/// start and its end.
#[test]
fn the_launcher_waits_a_little_longer_than_the_step() {
    let launcher = include_str!("../../roomlerdw/src/ends.rs");
    let secs = (BOUND + Duration::from_secs(30)).as_secs();
    for want in [
        format!("pub const OLD_FOLDER_BOUND: Duration = Duration::from_secs({secs});"),
        "pub const OLD_FOLDER_STEP: &str = \"clean-old-folder\";".into(),
    ] {
        assert!(launcher.contains(&want), "{want}");
    }
}

/// What the person put there is judged by its name. It is not opened: that would
/// fetch it from a cloud.
#[test]
fn the_persons_own_files_are_never_opened() {
    let case = case();
    let mine = ["notes.txt", "photo.JPG", "tool.exe", "data.bin", "Makefile"];
    let open: Vec<Busy> = mine
        .iter()
        .map(|name| {
            let file = case.old.join(name);
            std::fs::write(&file, "MZ mine").unwrap();
            Busy::on(&file, Busy::READ)
        })
        .collect();
    let ended = run_within(case);
    let opened: Vec<&str> = mine
        .into_iter()
        .zip(&open)
        .filter_map(|(name, open)| open.was_opened().then_some(name))
        .collect();
    // Closed before anything can end the test, and with it the folder.
    drop(open);
    assert_eq!(opened, [""; 0]);
    let (case, line) = ended.expect("the step ends");
    let mut want: Vec<&str> = LIBRARIES.into_iter().chain(mine).collect();
    want.sort_unstable();
    assert_eq!(case.left(), want, "{line}");
}

/// A file whose content is not on this disk is fetched by whoever opens it.
/// `FILE_ATTRIBUTE_OFFLINE` stands in for a cloud client's own two attributes,
/// which nobody else can set.
#[test]
fn a_file_that_is_not_on_this_disk_is_not_opened() {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};
    let take_away = |file: &Path| {
        let name: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a NUL-terminated name that outlives the call.
        assert_ne!(
            unsafe { SetFileAttributesW(name.as_ptr(), FILE_ATTRIBUTE_OFFLINE) },
            0
        );
    };
    // One of the package's programs: the folder cannot prove itself.
    let mut first = case();
    take_away(&first.old.join("roomlerd.exe"));
    first.untouched("do not carry our signature");
    // One of the person's, whatever its name: the libraries stay.
    let mut second = case();
    std::fs::write(second.old.join("notes.txt"), "mine").unwrap();
    take_away(&second.old.join("notes.txt"));
    let line = second.run();
    let mut want: Vec<&str> = LIBRARIES.to_vec();
    want.push("notes.txt");
    want.sort_unstable();
    assert_eq!(second.left(), want, "{line}");
}

#[test]
fn only_the_installers_form_names_a_folder() {
    let named = |text: &str| written_by_the_installer(&path(text).text);
    for text in [r"C:\Tools\Roomler\", r"d:\x\"] {
        assert_eq!(named(text), Some(PathBuf::from(text)), "{text}");
    }
    for text in [
        "",
        r"C:\",
        r"C:\Tools\Roomler",
        r"C:Tools\",
        r"C:\Tools\\",
        r"C:\Tools\..\Roomler\",
        r"C:\.\Roomler\",
        r"C:/Tools/",
        r"%LOCALAPPDATA%\Roomler\",
        r"C:\%X%\Roomler\",
        r"\\server\share\Roomler\",
        r"\\?\C:\Roomler\",
        "\"C:\\Tools\\\"",
        r"C:\Tools:x\",
        "Я:\\Roomler\\",
        "€",
    ] {
        assert_eq!(named(text), None, "{text}");
    }
}

/// Every other entry stays where it is and as it is, an empty one and one that is
/// no text too.
#[test]
fn the_rest_of_path_stays_byte_for_byte() {
    let mut odd = path(r";C:\a;;c:\X\;D:\b\;C:\x;C:\x\;").text;
    odd.push(0xD800);
    let before = UserPath {
        kind: SZ,
        text: odd,
    };
    let mut want = path(r";C:\a;;D:\b\;C:\x;").text;
    want.push(0xD800);
    let gone = without(&before, Path::new(r"C:\x\"), false);
    assert_eq!((gone.kind, &gone.text), (SZ, &want));
    let last = without(&before, Path::new(r"C:\x\"), true);
    want.extend(r";c:\X\".encode_utf16());
    assert_eq!(last.text, want);
}

/// The names here are the package's own, no more and no fewer.
#[test]
fn the_files_are_those_of_the_per_user_package() {
    let wxs = include_str!("../wix/main.wxs");
    let mut shipped: Vec<&str> = wxs
        .split("<File")
        .skip(1)
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(|rest| {
            let rest = rest.split_once("Name='").unwrap().1;
            rest.split_once('\'').unwrap().0
        })
        .collect();
    let texts = TEXTS.map(|(name, _)| name);
    let mut known: Vec<&str> = PROGRAMS.into_iter().chain(LIBRARIES).chain(texts).collect();
    shipped.sort_unstable();
    known.sort_unstable();
    assert_eq!(known, shipped);
    let sources = [
        include_str!("../../../LICENSE"),
        include_str!("../packaging/windows/README.txt"),
    ];
    for ((name, words), text) in TEXTS.into_iter().zip(sources) {
        assert!(text.contains(words), "{name}");
    }
    // What proves the folder to the next update is the last to go.
    assert_eq!(PROGRAMS.last(), Some(&DAEMON));
}

/// The step is the MSI's last word: after the commit, as the person, and its
/// failure is nobody's.
#[test]
fn the_msi_runs_the_step_after_its_commit() {
    let wxs = include_str!("../wix/main.wxs");
    let action = wxs.split_once("Id='CleanOldFolder'").unwrap().1;
    let action = action.split_once("/>").unwrap().0;
    for want in [
        "ExeCommand='clean-old-folder'",
        "Execute='commit'",
        "Impersonate='yes'",
        "Return='ignore'",
    ] {
        assert!(action.contains(want), "{want}: {action}");
    }
}
