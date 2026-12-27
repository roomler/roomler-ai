// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The starts of programs that are not ours: a tool of Windows, the shell of
//! the machine. Each is named by its full path, and its file is kept open
//! across the start as those of our own programs are.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

use crate::{Deadline, Kept, Use, keep};

/// `C:\Windows\System32`, as the kernel knows it: never from `%SystemRoot%` or
/// `%windir%`, which a limited process can override for its own user in
/// `HKCU\Environment`.
pub fn system_directory() -> PathBuf {
    let mut buf = [0u16; 512];
    // SAFETY: the buffer and its length in characters, for one call.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    OsString::from_wide(&buf[..len]).into()
}

/// A program that ships with Windows, by its full path: `name` in System32, and
/// Windows PowerShell in the folder it has below that. Never a bare name.
pub fn windows_tool(name: &str) -> PathBuf {
    let system = system_directory();
    if name.eq_ignore_ascii_case("powershell.exe") {
        return system.join(r"WindowsPowerShell\v1.0").join(name);
    }
    system.join(name)
}

/// The first `name` in the folders of `%PATH%`: a program that somebody
/// installed on this machine, as PowerShell 7 is.
pub fn on_the_path(name: &str) -> Option<PathBuf> {
    in_folders(&std::env::var_os("PATH")?, name)
}

/// By the entry itself: PowerShell 7 from the Store is a link that only a start
/// can follow.
fn in_folders(folders: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(folders)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(name))
        .find(|file| std::fs::symlink_metadata(file).is_ok_and(|entry| !entry.is_dir()))
}

/// [`keep`] of the file `program` for its start, by whatever call. Let go of it
/// right after that one.
///
/// ⚠️ `program` is a full path ([`windows_tool`], [`on_the_path`]).
pub fn keep_program(program: &OsStr, until: Deadline) -> std::io::Result<Kept> {
    let program = Path::new(program);
    if !program.is_absolute() {
        return Ok(Kept { files: None });
    }
    keep(program, Use::Start, until)
}

/// `command` started, with its program's file kept open for that
/// ([`keep_program`]). An error that [`crate::is_held`] knows: another program
/// has that file, and nothing was started.
pub fn spawn_kept(command: &mut Command, until: Deadline) -> std::io::Result<Child> {
    let _kept = keep_program(command.get_program(), until)?;
    command.spawn()
}

/// `Command::output`, started as [`spawn_kept`] starts it. The child has
/// nothing to read.
pub fn output_kept(command: &mut Command, until: Deadline) -> std::io::Result<Output> {
    let command = command.stdin(Stdio::null());
    spawn_kept(command.stdout(Stdio::piped()).stderr(Stdio::piped()), until)?.wait_with_output()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_support::{Holder, Kind, NOBODYS, done_beside};
    use crate::{again, is_held};

    /// How long a start that waits is watched.
    const LATER: Duration = Duration::from_secs(3);

    /// A tool of Windows, copied to where a test may keep it.
    fn copy_of(name: &str, dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::copy(windows_tool("where.exe"), &path).expect("copy a tool");
        path
    }

    fn help_of(program: &Path) -> Command {
        let mut command = Command::new(program);
        command.arg("/?");
        command
    }

    /// No start of this process waits for a program that has the tool open.
    #[test]
    fn a_tool_in_use_is_not_started() {
        type Start = fn(&Path) -> std::io::Result<()>;
        let starts: [(&str, Start); 2] = [
            ("spawn_kept", |program| {
                let mut quiet = help_of(program);
                quiet.stdout(Stdio::null()).stderr(Stdio::null());
                spawn_kept(&mut quiet, Deadline::for_a_start()).map(|mut child| {
                    let _ = child.wait();
                })
            }),
            ("output_kept", |program| {
                output_kept(&mut help_of(program), Deadline::for_a_start()).map(drop)
            }),
        ];
        for (name, start) in starts {
            for kind in Kind::STOP_A_READ {
                let dir = tempfile::tempdir().expect("tempdir");
                let (used, free) = (copy_of("used.exe", &dir), copy_of("free.exe", &dir));
                let holder = Holder::of(&used, kind);
                let held = done_beside(Some(&holder), LATER, move || start(&used));
                let other = done_beside(Some(&holder), LATER, move || {
                    let until = Deadline::after(NOBODYS);
                    again(
                        until,
                        |s| matches!(s, Err(e) if is_held(e)),
                        || start(&free),
                    )
                });
                let waited = [held.is_none(), other.is_none()];
                assert_eq!(waited, [false; 2], "{name}, {kind:?}: this one, the other");
                let e = held.unwrap().expect_err("it is held");
                assert!(is_held(&e), "{name}, {kind:?}: {e}");
                other.unwrap().expect("the other one starts");
            }
        }
    }

    /// The file is let go of before anybody waits for the child, and what the
    /// child wrote and answered is what `Command::output` gives.
    #[test]
    fn a_free_tool_answers_as_before() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = copy_of("tool.exe", &dir);
        let until = Deadline::after(NOBODYS);
        for (what, found) in [("tool.*", true), ("none.*", false)] {
            let mut look = Command::new(&program);
            look.arg("/r").arg(dir.path()).arg(what);
            let ours = output_kept(&mut look, until).expect("starts");
            assert_eq!(ours, look.output().expect("starts"), "{what}");
            let answered = [ours.status.success(), !ours.stdout.is_empty()];
            assert_eq!(answered, [found; 2], "{what}: {ours:?}");
        }

        let stays = dir.path().join("stays.exe");
        std::fs::copy(windows_tool("ping.exe"), &stays).expect("copy a tool");
        let mut ping = Command::new(&stays);
        ping.args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null());
        let mut child = spawn_kept(&mut ping, until).expect("starts");
        // Only somebody who shares no deletion refuses this.
        let refused = |r: &std::io::Result<()>| r.is_err();
        let moved = again(Deadline::after(NOBODYS), refused, || {
            std::fs::rename(&stays, dir.path().join("moved.exe"))
        });
        let lives = child.try_wait().expect("asks").is_none();
        let _ = child.kill();
        let _ = child.wait();
        moved.expect("nobody has it");
        assert!(lives, "it was moved while its child ran");
    }

    /// What is no file fails as it always has, and not as one in use.
    #[test]
    fn a_program_that_is_not_there_is_not_held() {
        for program in [r"C:\no such folder\tool.exe", "no-such-tool-of-ours.exe"] {
            let e =
                spawn_kept(&mut Command::new(program), Deadline::one_ask()).expect_err("not there");
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{program}");
        }
    }

    #[test]
    fn a_tool_of_windows_has_a_full_path() {
        for name in ["cmd.exe", "powershell.exe", "PowerShell.exe", "sc.exe"] {
            let path = windows_tool(name);
            assert!(path.is_absolute() && path.is_file(), "{}", path.display());
            assert_eq!(path.file_name(), Some(OsStr::new(name)));
        }
    }

    /// The first folder that has it, by its name alone, and never one that is
    /// named from where the process stands.
    #[test]
    fn a_program_on_the_path_is_the_first_one_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = |name: &str| dir.path().join(name);
        for name in ["none", "folder", "first", "second"] {
            std::fs::create_dir(folder(name)).expect("make a folder");
        }
        std::fs::create_dir(folder("folder").join("pwsh.exe")).expect("make a folder");
        for name in ["first", "second"] {
            std::fs::write(folder(name).join("pwsh.exe"), name).expect("write");
        }
        let all = ["none", "folder", "first", "second"].map(folder);
        let path = std::env::join_paths(all.iter().map(PathBuf::as_path)).expect("a path");
        assert_eq!(
            in_folders(&path, "pwsh.exe"),
            Some(folder("first").join("pwsh.exe"))
        );
        assert_eq!(in_folders(&path, "other.exe"), None);
        assert_eq!(in_folders(OsStr::new(r".;crates;"), "Cargo.toml"), None);
    }
}
