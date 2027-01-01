// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3834 — on a Mac, a per-user command of ours that runs as root does not
//! write in another account's home: it refuses, changes nothing and says what
//! to run instead.
//!
//! macOS's sudo leaves `HOME` on the person's home. So a command typed with
//! `sudo` that finds its folder through `HOME` made that folder and its files
//! as root in the person's home, and the person's own daemon or CLI could then
//! not write there, or not read its own config.
//!
//! **One rule, the same for every command** ([`refuse`]): this process is
//! root, and the folder it would write to lies in a home that the account
//! database gives another account. It does not ask whether `sudo` was used.
//! `sudo -H`, a root shell with its own home, `sudo -u <person>` and a root
//! job of launchd's do not meet it.
//!
//! On Linux a root command uses root's own folders whatever `HOME` says
//! (`appdirs::own_folders`, #3866), and on Windows there is no such command.

use std::path::{Path, PathBuf};

/// A command that [`refuse`] stopped: its answer to the person, and the error
/// it ends with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "this command runs as root, and it would write into the home folder of {account}: {}. \
     Nothing was changed. {instead}",
    folder.display()
)]
pub struct InAnothersHome {
    /// The account whose home it is, as the account database spells it.
    pub account: String,
    /// The folder the command would have written to.
    pub folder: PathBuf,
    /// What to do instead, in a sentence or two of the command's own.
    pub instead: &'static str,
}

/// `Err` when this process is root and `folder`, which it is about to write to,
/// lies in another account's home. A command calls it before it makes, changes
/// or sends anything. `instead` never names a command that would run as root
/// in a home.
#[cfg(target_os = "macos")]
pub fn refuse(folder: &Path, instead: &'static str) -> Result<(), InAnothersHome> {
    use crate::appdirs::{account_entry, own_home};
    // SAFETY: `geteuid` is a thread-safe read of the caller's own credentials.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let behind_sudo = std::env::var("SUDO_UID")
        .ok()
        .and_then(|uid| uid.parse().ok());
    match whose_home(folder, own_home().as_deref(), behind_sudo, account_entry) {
        None => Ok(()),
        Some(account) => Err(InAnothersHome {
            account: account.name.to_string_lossy().into_owned(),
            folder: folder.to_path_buf(),
            instead,
        }),
    }
}

/// Off macOS a root command of ours writes in no other account's home by
/// itself: nothing to refuse.
#[cfg(not(target_os = "macos"))]
pub fn refuse(_folder: &Path, _instead: &'static str) -> Result<(), InAnothersHome> {
    Ok(())
}

/// The nearest folder at or above a path that exists, when this process cannot
/// write in it: what stops a person's own command on a Mac where an earlier
/// run with sudo made that folder as root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InTheWay {
    pub folder: PathBuf,
    /// The account it belongs to: its name, else its uid.
    pub owner: String,
}

/// [`InTheWay`] for `folder`, which need not exist yet; `None` when this
/// process can write there. macOS only, as [`refuse`] is: `None` elsewhere.
#[cfg(target_os = "macos")]
pub fn in_the_way(folder: &Path) -> Option<InTheWay> {
    blocked(folder)
}

/// Off macOS our commands never made such a folder ([`refuse`]).
#[cfg(not(target_os = "macos"))]
pub fn in_the_way(_folder: &Path) -> Option<InTheWay> {
    None
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn blocked(folder: &Path) -> Option<InTheWay> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let folder = std::path::absolute(folder).ok()?;
    let (above, found) = folder
        .ancestors()
        .find_map(|above| Some((above, std::fs::symlink_metadata(above).ok()?)))?;
    let path = std::ffi::CString::new(above.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    if above.is_dir() && unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } == 0 {
        return None;
    }
    let owner = crate::appdirs::account_entry(found.uid()).map_or_else(
        || format!("uid {}", found.uid()),
        |account| account.name.to_string_lossy().into_owned(),
    );
    Some(InTheWay {
        folder: above.to_path_buf(),
        owner,
    })
}

/// The account other than this process's own whose home holds `folder`, which
/// need not exist yet.
///
/// Every folder above it that exists is held against two homes: the one of the
/// account that owns it, and the one of the account behind sudo, which finds a
/// home that somebody else owns. A folder is a home when it is the same folder
/// as the one the database names, so another spelling of a path (say, a
/// letter's case) changes nothing. `own` ends the walk: root's own home is
/// never another's. The path is walked as it is given and as the system
/// resolves it (`/var` is `/private/var` on a Mac).
#[cfg(any(target_os = "macos", all(test, unix)))]
fn whose_home(
    folder: &Path,
    own: Option<&Path>,
    behind_sudo: Option<u32>,
    account: impl Fn(u32) -> Option<crate::appdirs::AccountEntry>,
) -> Option<crate::appdirs::AccountEntry> {
    use std::os::unix::fs::MetadataExt;
    let which = |path: &Path| {
        let found = std::fs::metadata(path).ok()?;
        Some((found.dev(), found.ino(), found.uid()))
    };
    let same = |home: &Path, dev: u64, ino: u64| {
        // `/` is a service account's home on some systems, and nobody's folder.
        home.parent().is_some() && which(home).is_some_and(|(d, i, _)| (d, i) == (dev, ino))
    };
    let folder = std::path::absolute(folder).ok()?;
    let resolved = folder
        .ancestors()
        .find_map(|above| std::fs::canonicalize(above).ok());
    for path in [Some(folder.clone()), resolved].into_iter().flatten() {
        for above in path.ancestors() {
            let Some((dev, ino, owner)) = which(above) else {
                continue;
            };
            if own.is_some_and(|own| same(own, dev, ino)) {
                break;
            }
            let theirs = [Some(owner), behind_sudo]
                .into_iter()
                .flatten()
                .filter(|uid| *uid != 0)
                .filter_map(&account)
                .find(|account| same(&account.home, dev, ino));
            if theirs.is_some() {
                return theirs;
            }
        }
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::appdirs::AccountEntry;
    use std::os::unix::fs::{MetadataExt, symlink};

    /// A tree with a root's home and a person's, as this test's account owns
    /// it: the database stands in for both.
    struct Homes {
        _dir: tempfile::TempDir,
        root: PathBuf,
        person: PathBuf,
        me: u32,
    }

    /// Of the account behind sudo, in the cells where nobody owns by uid.
    const BEHIND: u32 = 4_000_000;

    fn homes() -> Homes {
        let dir = tempfile::tempdir().expect("a folder");
        let at = dir.path().canonicalize().expect("it is there");
        let (root, person) = (at.join("root"), at.join("Users/anna"));
        std::fs::create_dir_all(root.join("Library")).expect("root's home");
        std::fs::create_dir_all(person.join("Library")).expect("the person's home");
        let me = std::fs::metadata(&person).expect("it is there").uid();
        Homes {
            _dir: dir,
            root,
            person,
            me,
        }
    }

    impl Homes {
        /// Whose home `folder` lies in, with a database where the test's own
        /// account has the person's home (`by_owner`), or the one behind sudo.
        fn whose(&self, folder: &Path, by_owner: bool) -> Option<String> {
            let uid = if by_owner { self.me } else { BEHIND };
            let entry = |asked: u32| {
                (asked == uid).then(|| AccountEntry {
                    uid: asked,
                    name: "anna".into(),
                    gid: 20,
                    home: self.person.clone(),
                })
            };
            whose_home(
                folder,
                Some(&self.root),
                (!by_owner).then_some(BEHIND),
                entry,
            )
            .map(|account| account.name.to_string_lossy().into_owned())
        }
    }

    #[test]
    fn a_folder_in_another_accounts_home_is_theirs_made_or_not() {
        let homes = homes();
        // Root owns everything a test run by root makes, and a home is found
        // by its owner only for another account: that half is the other cell's.
        for by_owner in [homes.me != 0, false] {
            for folder in ["", "Library", "Library/LaunchAgents/deep/er"] {
                let folder = homes.person.join(folder);
                assert_eq!(
                    homes.whose(&folder, by_owner).as_deref(),
                    Some("anna"),
                    "{} by_owner={by_owner}",
                    folder.display()
                );
            }
        }
    }

    #[test]
    fn roots_own_home_and_a_folder_in_nobodys_home_are_not_anothers() {
        let homes = homes();
        let elsewhere = homes.person.parent().expect("Users").join("Shared/x");
        for folder in [homes.root.clone(), homes.root.join("Library/x"), elsewhere] {
            for by_owner in [homes.me != 0, false] {
                assert_eq!(homes.whose(&folder, by_owner), None, "{}", folder.display());
            }
        }
        assert_eq!(homes.whose(Path::new("/etc/roomler"), false), None);
    }

    #[test]
    fn another_spelling_of_the_home_is_the_same_home() {
        let homes = homes();
        // As `/var` and `/private/var` are one folder on a Mac.
        let users = homes.person.parent().expect("Users");
        let also = homes.root.with_file_name("AlsoUsers");
        symlink(users, &also).expect("a second name");
        assert_eq!(
            homes.whose(&also.join("anna/x"), false).as_deref(),
            Some("anna")
        );
        let dots = homes.root.join("../Users/anna/x");
        assert_eq!(homes.whose(&dots, false).as_deref(), Some("anna"));
    }

    #[test]
    fn an_account_whose_home_is_the_root_folder_owns_nobodys_path() {
        let entry = |uid: u32| {
            Some(AccountEntry {
                uid,
                name: "service".into(),
                gid: 1,
                home: PathBuf::from("/"),
            })
        };
        let at = Path::new("/etc/roomler/config.toml");
        assert_eq!(whose_home(at, None, Some(BEHIND), entry), None);
    }

    #[test]
    fn the_refusal_names_the_account_the_folder_and_what_to_run() {
        let said = InAnothersHome {
            account: "anna".into(),
            folder: "/Users/anna/Library".into(),
            instead: "Run it without sudo.",
        }
        .to_string();
        assert_eq!(
            said,
            "this command runs as root, and it would write into the home folder of anna: \
             /Users/anna/Library. Nothing was changed. Run it without sudo."
        );
    }

    #[test]
    fn a_folder_this_process_cannot_write_in_is_in_the_way() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` never fails.
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes everywhere
        }
        let homes = homes();
        let library = homes.person.join("Library");
        assert_eq!(blocked(&library.join("not/there/yet")), None);
        let shut = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(&library, shut).expect("its owner may");
        for asked in [library.clone(), library.join("not/there/yet")] {
            let found = blocked(&asked).expect("it is in the way");
            assert_eq!(found.folder, library, "the nearest folder there is");
            assert!(!found.owner.is_empty(), "{found:?}");
        }
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&library, open).expect("its owner may");
        assert_eq!(blocked(&library), None);
        // A file where the folder belongs is in the way too.
        std::fs::write(library.join("file"), "x").expect("writable again");
        assert!(blocked(&library.join("file")).is_some());
    }

    /// A test of ours is not root: nothing is refused, whatever the folder.
    #[test]
    fn a_process_that_is_not_root_is_never_refused() {
        // SAFETY: `geteuid` never fails.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let home = crate::appdirs::own_home().expect("this account's home");
        assert_eq!(refuse(&home, "-"), Ok(()));
    }
}
