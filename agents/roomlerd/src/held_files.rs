// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5122 — another program has one of our files open while the per-Machine
//! product is updated.
//!
//! Restart Manager used to end such a program, and Windows Installer then
//! replaced the file. The package leaves other programs alone now, so an update
//! has to live with one. What matters is one right: a program that opened the
//! file without sharing its deletion keeps Windows Installer from moving it away.
//! The update then ends 3010, the new product is registered, the new
//! `roomlerd.exe` waits for the next boot, and the service runs the old one.
//!
//! Two things keep that from costing a device its updates, or its connection:
//!
//! - **Most holders let go within seconds** (a scan, an inventory). The step that
//!   stops the service waits for them, once it has stopped, for at most
//!   [`LET_GO_BOUND`] ([`wait_for_ours`]). Nothing held costs one look at seven
//!   files.
//! - **Where one did not**, the updater of the old file sees a newer release at
//!   every check, and used to install it again each time: a `msiexec /i` of a
//!   product that is there already, which replaces nothing and restarts the
//!   service. Now it sees that the installed product is that release
//!   ([`next`]). While the file is held it leaves it alone and says so in the last
//!   install's record. Once it is not, it runs the same MSI again with
//!   `REINSTALL=ALL`, which puts the older file right, with no restart of Windows.
//!   At most once in [`FINISH_AGAIN_AFTER`] for one release, so a device on which
//!   that does not help is not taken offline at every check.
//! - **A release that was pulled** while its update waits leaves the feed at an
//!   older one, which Windows Installer refuses to put over the newer product. That
//!   is left alone too.
//!
//! It does not read what is pending for the boot, because nothing hangs on it: a
//! file that can be replaced is replaced, and one that cannot has to wait whether
//! the boot has it or not. What the held update left there is the installed
//! product's own file: its install took out every older one as it succeeded
//! (#5113, `DropOlderReplacements`). Finishing is a maintenance run: once the file
//! at the path is that copy, the run takes out what waited (#5133,
//! `DropFinishedReplacements`). While it waits, the service host sees to it that the
//! copy is still there (`win_service/boot_ops.rs`).
//!
//! An update that FAILED is something else (#5125): there the installed product
//! is still the old one, so [`next`] says [`Next::Go`].

#[cfg(any(target_os = "windows", test))]
use crate::install_detect::{Flavour, InstalledProduct};
#[cfg(any(target_os = "windows", test))]
use chrono::{DateTime, Utc};
#[cfg(any(target_os = "windows", test))]
use std::cmp::Ordering;
use std::path::Path;
use std::time::Duration;

/// The programs and libraries the per-Machine MSI puts in the install folder.
/// Not its text files: one of those held for the boot keeps nothing back.
pub const PROGRAM_FILES: [&str; 7] = [
    "roomlerd.exe",
    "roomler.exe",
    "roomlerdw.exe",
    "wintun.dll",
    "msvcp140.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
];

/// How long the installer's stop waits for our files to be let go. The service is
/// down meanwhile, and the file can still go in later, so it covers a scan and no
/// more. With the stop before it (35 s) it stays far inside the 10 min after which
/// the watcher of an update ends `msiexec`.
pub const LET_GO_BOUND: Duration = Duration::from_secs(30);

/// The step between two looks.
const LET_GO_POLL: Duration = Duration::from_millis(200);

/// How long after one try to finish a held update the updater leaves the next.
pub const FINISH_AGAIN_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether another program keeps Windows from moving or deleting `path`: opening
/// it for deletion, sharing everything ourselves, is refused with a sharing
/// violation. A program that RUNS from the file does not refuse it, ours
/// included: Windows Installer moves a running image aside. Any other answer (no
/// such file, no right to delete it) is no hold that a wait could outlast.
///
/// The installer's step runs as LocalSystem and has that right. An updater in the
/// session of a person without administrator rights does not: it reads a held file
/// as free, and [`FINISH_AGAIN_AFTER`] alone keeps its tries a day apart.
#[cfg(target_os = "windows")]
pub fn is_held(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_ALL)
        .open(path)
        .is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

/// Unix package managers replace a file whoever reads it.
#[cfg(not(target_os = "windows"))]
pub fn is_held(_path: &Path) -> bool {
    false
}

/// What a wait for our files came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    /// The files that were held at the first look.
    pub held: Vec<&'static str>,
    /// Those that still were at the end.
    pub left: Vec<&'static str>,
    pub took: Duration,
}

impl Waited {
    /// What the installer's log says of it; nothing where nothing was held.
    pub fn words(&self) -> Option<String> {
        if self.held.is_empty() {
            return None;
        }
        let secs = self.took.as_secs_f32();
        Some(if self.left.is_empty() {
            format!(
                "Another program had {} open; it let go after {secs:.1} s.",
                self.held.join(", ")
            )
        } else {
            format!(
                "Another program still has {} open after {secs:.1} s: what this run cannot \
                 replace waits for the next restart of Windows.",
                self.left.join(", ")
            )
        })
    }
}

/// Wait until `held` answers with no file, at most `bound`. `elapsed` is the time
/// since the wait began; `pause` sleeps.
fn wait_until_let_go(
    mut held: impl FnMut() -> Vec<&'static str>,
    bound: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> Waited {
    let first = held();
    let mut left = first.clone();
    loop {
        let took = elapsed();
        if left.is_empty() || took >= bound {
            return Waited {
                held: first,
                left,
                took,
            };
        }
        pause(LET_GO_POLL.min(bound - took));
        left = held();
    }
}

/// The installer's wait, once our own service has stopped, for whoever else has
/// our files in `dir` open.
pub fn wait_for_ours(dir: &Path) -> Waited {
    let began = std::time::Instant::now();
    let waited = wait_until_let_go(
        || {
            PROGRAM_FILES
                .into_iter()
                .filter(|name| is_held(&dir.join(name)))
                .collect()
        },
        LET_GO_BOUND,
        || began.elapsed(),
        std::thread::sleep,
    );
    tracing::info!(held = ?waited.held, left = ?waited.left, took_ms = waited.took.as_millis() as u64, "our files are let go, or the wait is over");
    waited
}

/// What an update check does about the newer release it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The installed product is not that release yet: install it.
    Go,
    /// It is, and only our file is older: run the same MSI again, with
    /// `REINSTALL=ALL`.
    Finish,
    /// It is, or a newer one is, and there is nothing to do about it now. `about` is
    /// the installed release, whose install the record is of.
    Leave { about: String, why: String },
}

/// The newest installed per-Machine product: how its version compares with release
/// `latest`, and that version.
#[cfg(any(target_os = "windows", test))]
fn installed<'a>(latest: &str, products: &'a [InstalledProduct]) -> Option<(Ordering, &'a str)> {
    use crate::version_sweep::{own_msi_version, parse_msi_version};
    products
        .iter()
        .filter(|product| product.flavour == Flavour::PerMachine)
        .filter_map(|product| product.version.as_deref())
        .max_by_key(|version| parse_msi_version(version))
        .map(|version| {
            let wanted = own_msi_version(&crate::updater::bare_version(latest));
            (parse_msi_version(version).cmp(&wanted), version)
        })
}

/// [`Next`] for the release `latest`, newer than the `current` this process is.
#[cfg(any(target_os = "windows", test))]
fn next(
    latest: &str,
    current: &str,
    products: &[InstalledProduct],
    held: impl FnOnce() -> bool,
    tried_lately: impl FnOnce() -> bool,
) -> Next {
    let latest = crate::updater::bare_version(latest);
    match installed(&latest, products) {
        Some((Ordering::Equal, _)) => {}
        Some((Ordering::Greater, newer)) => {
            return Next::Leave {
                about: newer.to_string(),
                why: format!(
                    "{newer} is installed, but roomlerd.exe is still {current}, and the update \
                     feed names {latest}, which cannot go in over a newer one. The new file goes \
                     in at the next restart of Windows (Restart, not Shut down), or with a \
                     release after {newer}"
                ),
            };
        }
        _ => return Next::Go,
    }
    let why = if held() {
        format!(
            "{latest} is installed, but roomlerd.exe is still {current}: another program has the \
             file open. The new one goes in at the first check after that program lets go, or at \
             the next restart of Windows (Restart, not Shut down)"
        )
    } else if tried_lately() {
        format!(
            "{latest} is installed, but roomlerd.exe is still {current}, also after a try within \
             the last day to put the new one in. The next try comes a day after that one; a \
             restart of Windows may finish it before"
        )
    } else {
        return Next::Finish;
    };
    Next::Leave { about: latest, why }
}

/// The marker of the last try to finish a held update, beside `update-attempt`.
#[cfg(target_os = "windows")]
fn finish_marker() -> Option<std::path::PathBuf> {
    crate::logging::log_dir().map(|dir| dir.join("finish-attempt"))
}

/// Mark a try to finish `release` in `marker`: whether it is on disk.
#[cfg(any(target_os = "windows", test))]
fn mark_try(marker: &Path, release: &str, now: DateTime<Utc>) -> bool {
    let release = crate::updater::bare_version(release);
    crate::updater::write_attempt_marker(marker, &format!("{release} {}\n", now.to_rfc3339()))
}

/// Take that back: the installer never had its turn.
#[cfg(any(target_os = "windows", test))]
fn unmark_try(marker: &Path) {
    crate::updater::write_attempt_marker(marker, "");
}

/// Whether `marker` tells of a try to finish `release` within
/// [`FINISH_AGAIN_AFTER`]. A time ahead of `now` was written by a clock that has been
/// set back since, and says nothing about how long ago that was: no try.
#[cfg(any(target_os = "windows", test))]
fn tried_lately(marker: &Path, release: &str, now: DateTime<Utc>) -> bool {
    let Ok(text) = std::fs::read_to_string(marker) else {
        return false;
    };
    let Some((tried, at)) = text.trim().split_once(' ') else {
        return false;
    };
    let ago = DateTime::parse_from_rfc3339(at)
        .ok()
        .and_then(|at| now.signed_duration_since(at).to_std().ok());
    tried == crate::updater::bare_version(release)
        && ago.is_some_and(|ago| ago < FINISH_AGAIN_AFTER)
}

/// What `msiexec` ends with, having done nothing, while another install runs
/// (`ERROR_INSTALL_ALREADY_RUNNING`).
#[cfg(target_os = "windows")]
pub(crate) const ANOTHER_INSTALL_RUNS: i32 = 1618;

/// The try [`finishes`] marked never began: the prompt was declined, or
/// [`ANOTHER_INSTALL_RUNS`]. The next check may try again.
#[cfg(target_os = "windows")]
pub(crate) fn never_began() {
    if let Some(marker) = finish_marker() {
        unmark_try(&marker);
    }
}

/// #5125 — whether the installed product is `running`: the program that runs can be a
/// new one whose install is being taken back.
#[cfg(target_os = "windows")]
pub(crate) fn is_installed(running: &str, per_machine: bool) -> bool {
    use crate::version_sweep::{own_msi_version, parse_msi_version};
    let flavour = if per_machine {
        Flavour::PerMachine
    } else {
        Flavour::PerUser
    };
    let own = own_msi_version(running);
    crate::install_detect::enumerate_installed_products()
        .iter()
        .filter(|product| product.flavour == flavour)
        .any(|product| product.version.as_deref().map(parse_msi_version) == Some(own))
}

/// [`next`] on this device, for the updater's check. A per-user install is left to
/// what it did before: its MSI is another (docs/installation.md).
#[cfg(target_os = "windows")]
pub(crate) fn next_here(latest: &str) -> Next {
    use crate::updater::WindowsInstallFlavour;
    if crate::updater::current_install_flavour() != WindowsInstallFlavour::PerMachine {
        return Next::Go;
    }
    next(
        latest,
        env!("CARGO_PKG_VERSION"),
        &crate::install_detect::enumerate_installed_products(),
        || std::env::current_exe().is_ok_and(|exe| is_held(&exe)),
        || finish_marker().is_some_and(|m| tried_lately(&m, latest, Utc::now())),
    )
}

/// Off Windows no installer leaves a file for the boot.
#[cfg(not(target_os = "windows"))]
pub(crate) fn next_here(_latest: &str) -> Next {
    Next::Go
}

/// The property that makes `msiexec /i` of an installed product put its older
/// files right. With none it replaces nothing. The default `REINSTALLMODE`
/// (`omus`) copies a file that is missing or older, so one that is right already
/// is not touched, whoever has it open.
#[cfg(any(target_os = "windows", test))]
pub(crate) const FINISH_PROPERTY: (&str, &str) = ("REINSTALL", "ALL");

/// Whether an installer of release `latest` that is about to run finds its product
/// installed, and so needs [`FINISH_PROPERTY`]. The try is marked on disk first,
/// and one that cannot be marked does not run: without the mark the next check
/// would try again, and the one after it.
#[cfg(target_os = "windows")]
pub(crate) fn finishes(latest: &str) -> anyhow::Result<bool> {
    let products = crate::install_detect::enumerate_installed_products();
    if !matches!(installed(latest, &products), Some((Ordering::Equal, _))) {
        return Ok(false);
    }
    let marked = finish_marker().is_some_and(|m| mark_try(&m, latest, Utc::now()));
    anyhow::ensure!(
        marked,
        "{latest} is installed already, and the try to put its files in could not be recorded"
    );
    tracing::info!(
        latest,
        "the installed product is this release already: its older files are replaced"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn product(flavour: Flavour, version: &str) -> InstalledProduct {
        InstalledProduct {
            flavour,
            product_code: "{00000000-0000-0000-0000-000000000000}".to_string(),
            version: Some(version.to_string()),
        }
    }

    fn asked(latest: &str, products: &[InstalledProduct], held: bool, lately: bool) -> Next {
        next(latest, "0.4.254", products, || held, || lately)
    }

    /// The update that ended 3010: the product is the release the feed names, and
    /// this file is the one before it. Up to #5122 each check installed it again.
    #[test]
    fn an_installed_release_is_not_installed_again_over_a_held_file() {
        let there = [product(Flavour::PerMachine, "0.4.255")];
        let Next::Leave { about, why } = asked("agent-v0.4.255", &there, true, false) else {
            panic!("repeated over a held file");
        };
        assert_eq!(about, "0.4.255");
        assert!(why.contains("another program has the file open"), "{why}");
        assert!(why.contains("still 0.4.254"), "{why}");
        // Held, and tried a while ago: it still says what it waits for.
        assert_eq!(
            asked("agent-v0.4.255", &there, true, true),
            Next::Leave { about, why }
        );
    }

    /// A release that was pulled while its update waits: the feed names the one before
    /// it, which Windows Installer refuses to put over the newer product. Nothing is
    /// tried, and the record of the installed release says why.
    #[test]
    fn a_product_newer_than_the_feed_is_left_alone() {
        let there = [
            product(Flavour::PerMachine, "0.4.256"),
            product(Flavour::PerMachine, "0.4.255"),
        ];
        let never = || panic!("not asked: no try could go in");
        for products in [&there[..1], &there[..]] {
            let next = next("agent-v0.4.255", "0.4.254", products, never, never);
            let Next::Leave { about, why } = next else {
                panic!("an install that the newer product refuses: {next:?}");
            };
            assert_eq!(about, "0.4.256");
            assert!(why.contains("0.4.256 is installed"), "{why}");
            assert!(why.contains("still 0.4.254"), "{why}");
            assert!(why.contains("0.4.255"), "{why}");
        }
        // The next release goes in over it.
        assert_eq!(asked("agent-v0.4.257", &there, true, true), Next::Go);
    }

    #[test]
    fn it_is_finished_once_the_file_is_let_go_and_at_most_once_a_day() {
        let there = [product(Flavour::PerMachine, "0.4.255")];
        assert_eq!(asked("agent-v0.4.255", &there, false, false), Next::Finish);
        let Next::Leave { why, .. } = asked("agent-v0.4.255", &there, false, true) else {
            panic!("tried again within the day");
        };
        assert!(why.contains("within the last day"), "{why}");
        assert!(FINISH_AGAIN_AFTER >= Duration::from_secs(24 * 3600));
    }

    /// The day counts for one release, by a clock that was right, and only where
    /// Windows Installer had its turn.
    #[test]
    fn a_try_counts_for_its_own_release_and_not_from_the_future() {
        let dir = tempfile::tempdir().expect("a folder");
        let marker = dir.path().join("finish-attempt");
        let at =
            |hours: i64| DateTime::from_timestamp(1_800_000_000 + hours * 3600, 0).expect("a time");
        let lately = |release: &str, hours: i64| tried_lately(&marker, release, at(hours));
        assert!(!lately("agent-v0.4.255", 0), "no marker");
        assert!(mark_try(&marker, "agent-v0.4.255", at(0)));
        assert!(lately("agent-v0.4.255", 0) && lately("0.4.255", 23));
        assert!(!lately("agent-v0.4.255", 24));
        // The release after it was held too, a few hours later.
        assert!(!lately("agent-v0.4.256", 5));
        // Marked while the clock was ahead, by an hour or by years.
        assert!(!lately("agent-v0.4.255", -1));
        assert!(!lately("agent-v0.4.255", -30_000));
        // The prompt was declined, or another install was running.
        unmark_try(&marker);
        assert!(!lately("agent-v0.4.255", 1), "a try that never began");
        // What is no marker of this updater's tells of no try.
        for text in [
            "",
            "0.4.255",
            "2026-12-23T08:00:00+00:00\n",
            "0.4.255 soon\n",
        ] {
            std::fs::write(&marker, text).expect("written");
            assert!(!lately("agent-v0.4.255", 1), "{text:?}");
        }
    }

    /// A release that is not installed is installed as ever, held or not: an
    /// update that failed (#5125), the first try, and the release after a held one.
    #[test]
    fn a_release_that_is_not_installed_goes_in_as_before() {
        for products in [
            vec![],
            vec![product(Flavour::PerMachine, "0.4.254")],
            // Another flavour's product says nothing about this one.
            vec![product(Flavour::PerUser, "0.4.255")],
            vec![InstalledProduct {
                version: None,
                ..product(Flavour::PerMachine, "")
            }],
        ] {
            let never = || panic!("not asked: nothing is installed at that release");
            assert_eq!(
                next("agent-v0.4.255", "0.4.254", &products, never, never),
                Next::Go
            );
        }
        // Held at 0.4.255 while 0.4.256 is out.
        let there = [product(Flavour::PerMachine, "0.4.255")];
        assert_eq!(asked("agent-v0.4.256", &there, true, true), Next::Go);
    }

    /// A wait on a virtual clock: `held_for` is how long the file stays open.
    fn waited(held_for: Duration) -> (Waited, u32) {
        let now = Cell::new(Duration::ZERO);
        let looks = Cell::new(0);
        let out = wait_until_let_go(
            || {
                looks.set(looks.get() + 1);
                if now.get() < held_for {
                    vec!["roomlerd.exe"]
                } else {
                    vec![]
                }
            },
            LET_GO_BOUND,
            || now.get(),
            |d| now.set(now.get() + d),
        );
        (out, looks.get())
    }

    #[test]
    fn nothing_held_costs_one_look_and_no_pause() {
        let (out, looks) = waited(Duration::ZERO);
        assert_eq!((looks, out.took), (1, Duration::ZERO));
        assert_eq!(out.words(), None);
    }

    #[test]
    fn a_short_hold_is_waited_out_and_a_long_one_is_not() {
        let (out, _) = waited(Duration::from_secs(4));
        assert!(
            out.left.is_empty() && out.took < Duration::from_secs(5),
            "{out:?}"
        );
        let said = out.words().expect("something was held");
        assert!(
            said.contains("roomlerd.exe") && said.contains("let go"),
            "{said}"
        );

        let (out, _) = waited(Duration::from_secs(3600));
        assert_eq!((out.left.len(), out.took), (1, LET_GO_BOUND));
        let said = out.words().expect("something is held");
        assert!(said.contains("next restart of Windows"), "{said}");
    }

    /// What finishes it is the same `msiexec /i`, told to put older files right,
    /// and still never a restart of Windows.
    #[test]
    fn the_finishing_run_reinstalls_and_restarts_nothing() {
        let argv = crate::updater::msiexec_argv_with_properties(
            Path::new("C:\\staged\\r.msi"),
            crate::updater::WindowsInstallFlavour::PerMachine,
            &[FINISH_PROPERTY],
        );
        assert_eq!(argv.last().map(String::as_str), Some("REINSTALL=ALL"));
        assert!(argv.contains(&"/norestart".to_string()), "{argv:?}");
    }

    /// The stop, this wait and the other bounded steps stay well inside the time
    /// after which an update's watcher ends its installer.
    #[test]
    fn the_wait_is_a_small_part_of_an_installers_time() {
        assert!(LET_GO_BOUND * 10 <= crate::post_install::INSTALLER_BUDGET);
    }

    /// Every program and library of the per-Machine package, and nothing else.
    #[test]
    fn the_files_are_the_packages() {
        let wxs = include_str!("../wix-perMachine/main.wxs");
        let mut packed: Vec<&str> = wxs
            .split("Name='")
            .skip(1)
            .filter_map(|rest| rest.split('\'').next())
            .filter(|name| name.ends_with(".exe") || name.ends_with(".dll"))
            .collect();
        let mut ours = PROGRAM_FILES.to_vec();
        packed.sort_unstable();
        ours.sort_unstable();
        assert_eq!(packed, ours);
    }

    /// The probe is the right Windows Installer needs: a handle that shares
    /// deletes does not hold a file, one that does not does, and a program that
    /// runs from the file, as this test does, does not.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_handle_that_does_not_share_deletes_holds_a_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().expect("a folder");
        let file = dir.path().join("roomlerd.exe");
        std::fs::write(&file, b"x").expect("written");
        assert!(!is_held(&file));
        assert!(!is_held(&dir.path().join("not-there.exe")));
        for (share, held) in [(0x1, true), (0x1 | 0x2, true), (0x1 | 0x2 | 0x4, false)] {
            let reader = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(share)
                .open(&file)
                .expect("opened");
            assert_eq!(is_held(&file), held, "share {share:#x}");
            drop(reader);
            assert!(!is_held(&file), "let go, share {share:#x}");
        }
        assert!(!is_held(&std::env::current_exe().expect("this program")));
        assert_eq!(wait_for_ours(dir.path()).held, Vec::<&str>::new());
    }
}
