// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Where `wintun.dll` is, the library behind the Windows adapter.
//!
//! It is loaded by its full path and from our own installation only: the folder
//! `lib` below the program's, or else the program's own folder.
//!
//! ⚠️ Both places stay. Packages lay the file beside the program today. The
//! folder is on the PATH, so a later package lays it in `lib`, where no program
//! of others finds it, and the daemon that meets that package may be this one:
//! a daemon that an update could not replace goes on running with the files of
//! the newer package around it.
#![cfg(windows)]

use std::io;
use std::path::{Path, PathBuf};

use roomler_no_wait::{Deadline, KeptOpen, keep_open};

const NAME: &str = "wintun.dll";

/// The folder below the program's own that is looked in first.
const BELOW: &str = "lib";

/// `config` with the library named by its full path, and the library kept open
/// until the second value is dropped: the create that follows loads it.
pub(super) fn named_in(config: &tun::Configuration) -> io::Result<(tun::Configuration, KeptOpen)> {
    let program = std::env::current_exe()?;
    let folder = folder_of_it(program.parent().unwrap_or(&program), |file| file.is_file())?;
    let kept = keep_open(&folder, &[NAME], Deadline::for_a_start())?;
    let mut config = config.clone();
    config.platform_config(|p| {
        p.wintun_file(folder.join(NAME));
    });
    Ok((config, kept))
}

/// The folder that has the library, of the two that may.
fn folder_of_it(program_folder: &Path, there: impl Fn(&Path) -> bool) -> io::Result<PathBuf> {
    let below = program_folder.join(BELOW);
    [below.as_path(), program_folder]
        .into_iter()
        .find(|folder| there(&folder.join(NAME)))
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{NAME} is in neither {} nor {}",
                    below.display(),
                    program_folder.display()
                ),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAMS: &str = r"C:\Program Files\Roomler";
    const BESIDE: &str = r"C:\Program Files\Roomler\wintun.dll";
    const IN_LIB: &str = r"C:\Program Files\Roomler\lib\wintun.dll";

    fn found(files: &[&str]) -> io::Result<PathBuf> {
        folder_of_it(Path::new(PROGRAMS), |file| {
            files.iter().any(|f| Path::new(f) == file)
        })
    }

    #[test]
    fn todays_package_has_it_beside_the_program() {
        assert_eq!(found(&[BESIDE]).unwrap(), Path::new(PROGRAMS));
    }

    #[test]
    fn a_later_package_has_it_below_and_that_one_comes_first() {
        let below = Path::new(PROGRAMS).join(BELOW);
        assert_eq!(found(&[IN_LIB]).unwrap(), below);
        assert_eq!(found(&[BESIDE, IN_LIB]).unwrap(), below);
    }

    /// Another place is not searched.
    #[test]
    fn with_neither_the_error_names_both_places() {
        let error = found(&[r"C:\Windows\System32\wintun.dll"]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            error.to_string(),
            format!(r"wintun.dll is in neither {PROGRAMS}\lib nor {PROGRAMS}")
        );
    }
}
