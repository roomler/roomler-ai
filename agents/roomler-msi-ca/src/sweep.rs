// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5368, #5356 — an uninstall takes what is Roomler's, and nothing else.
//!
//! Windows Installer leaves two things behind. The files of a product whose components
//! another product claims: a failed update of an account without administrator rights stays
//! registered with no package, and every later uninstall then leaves the folder (#5368).
//! And whatever a package did not bring: the desktop app, which the daemon fetches, its
//! entry for the sign-in, and the daemon's firewall rule (#5356).
//!
//! The plan is made while the product is still registered ([`leave_it`] decides whether
//! there is one), and carried out as a commit action: an uninstall that fails has taken
//! nothing. No step of it fails the uninstall, and each has a limit.

use roomler_boot_ops::pending_ops::{join_list, split_list};

use crate::{aside, look};

/// The immediate action that makes the plan.
pub const PLAN_ACTION: &str = "PlanSweep";
/// The commit action, and the property that hands it the [`Plan`].
pub const SWEEP_ACTION: &str = "SweepLeftovers";

/// In a [`Plan`]'s value: no shortcut. An empty part would be skipped.
const NONE: &str = "-";

/// The desktop app's program, as `companion.rs` names it.
pub const APP: &str = "roomler-desktop.exe";
/// The daemon's, which every install of ours has beside it.
const DAEMON: &str = "roomlerd.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Whether the package's own files go too, with the `PATH` entry, the shortcut and
    /// the values in the registry: in the per-User package, whose uninstall can leave them.
    pub whole: bool,
    /// Without a separator at its end.
    pub folder: String,
    /// The Start menu entry of the per-User package.
    pub shortcut: Option<String>,
    /// The package's files, by name.
    pub files: Vec<String>,
}

impl Plan {
    pub fn encode(&self) -> String {
        let kind = if self.whole { "whole" } else { "app" };
        let shortcut = self.shortcut.clone().unwrap_or_else(|| NONE.into());
        let mut parts = vec![kind.to_string(), self.folder.clone(), shortcut];
        parts.extend(self.files.iter().cloned());
        join_list(&parts)
    }

    pub fn decode(value: &str) -> Option<Self> {
        let parts = split_list(value);
        let [kind, folder, shortcut, files @ ..] = &parts[..] else {
            return None;
        };
        let whole = match kind.as_str() {
            "whole" => true,
            "app" => false,
            _ => return None,
        };
        // A folder of its own, on a drive: never a root, and never a relative path.
        let deep = folder.get(1..3) == Some(":\\") && folder.matches('\\').count() >= 2;
        (deep && !folder.ends_with('\\')).then(|| Self {
            whole,
            folder: folder.clone(),
            shortcut: (shortcut != NONE).then(|| shortcut.clone()),
            files: files.to_vec(),
        })
    }

    /// Whether `name` in the folder is Roomler's to delete.
    fn ours(&self, name: &str) -> bool {
        let packed = |name: &str| self.files.iter().any(|file| same(file, name));
        is_the_apps(name) || aside::was(name).is_some_and(packed) || (self.whole && packed(name))
    }
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The desktop app and what its updates leave: `.version`, `.new`, `.old`, `.old.<n>`.
pub fn is_the_apps(name: &str) -> bool {
    let name = name.to_lowercase();
    match name.strip_prefix(APP) {
        Some("" | ".version" | ".new" | ".old") => true,
        Some(rest) => rest
            .strip_prefix(".old.")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// Another product of the same kind that Windows Installer knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Other {
    pub version: String,
    /// Installed for this person, and not only advertised.
    pub installed: bool,
    /// The package that Windows keeps for it is there. A failed update has none, and
    /// nothing can uninstall or repair it.
    pub package: bool,
}

/// Why the folder belongs to somebody else, or `None` where this uninstall may take it: a
/// version as new as this one or newer that can be uninstalled itself, or a daemon there
/// that is newer than this package's.
pub fn leave_it(
    this: &str,
    others: &[Other],
    daemon_there: Option<&str>,
    daemon_packed: Option<&str>,
) -> Option<String> {
    let newer = |a: &str, b: &str| look::numbers(a) > look::numbers(b);
    let holds = |other: &&Other| other.installed && other.package && !newer(this, &other.version);
    if let Some(other) = others.iter().find(holds) {
        return Some(format!("{} is installed too", other.version));
    }
    match (daemon_there, daemon_packed) {
        (Some(there), Some(packed)) if newer(there, packed) => {
            Some(format!("the daemon there is {there}"))
        }
        _ => None,
    }
}

/// The `PATH` value without the entries that name `folder`, or `None` where it has none.
pub fn without(path: &str, folder: &str) -> Option<String> {
    let is_it = |entry: &&str| same(entry.trim().trim_end_matches('\\'), folder);
    let entries: Vec<&str> = path.split(';').collect();
    entries.iter().any(is_it).then(|| {
        let rest = entries.into_iter().filter(|entry| !is_it(entry));
        rest.collect::<Vec<_>>().join(";")
    })
}

/// The program that a sign-in entry of ours starts: what stands between the quotes.
pub fn program(entry: &str) -> Option<&str> {
    let (program, _) = entry.strip_prefix('"')?.split_once('"')?;
    (!program.is_empty()).then_some(program)
}

/// The root of the drive that `path` begins with, `X:\`. A path on the network has none.
pub fn drive(path: &str) -> Option<&str> {
    let root = path.get(..3)?;
    (root.as_bytes()[0].is_ascii_alphabetic() && root.ends_with(":\\")).then_some(root)
}

/// What the sweep does on the machine.
pub trait Place {
    fn names(&self, folder: &str) -> Vec<String>;
    fn is_there(&self, path: &str) -> bool;
    /// Whether [`drive`]'s root is that of a fixed disk of this computer.
    fn is_fixed(&self, drive: &str) -> bool;
    /// Whether none of `paths` is there and their disk is a fixed one, for the person of
    /// `hive` and asked with that person's own rights. Any doubt is no, and so is a person
    /// who is not signed in.
    fn are_gone(&self, hive: &str, paths: [String; 2]) -> bool;
    /// Ends every program that runs from the desktop app's files in `folder`; the ones
    /// that stay, in words.
    fn end_the_app(&self, folder: &str) -> Vec<String>;
    fn remove(&self, path: &str) -> Result<(), String>;
    /// Only an empty one.
    fn remove_folder(&self, folder: &str) -> Result<(), String>;
    /// The person's `PATH`, the shortcut, and the values in the registry.
    fn clear_the_account(&self, plan: &Plan);
    /// The entries for the sign-in, by hive, and the removal of one.
    fn entries(&self) -> Vec<(String, String)>;
    fn remove_entry(&self, hive: &str) -> Result<(), String>;
    /// The firewall rule that names the daemon in `folder`.
    fn remove_the_rule(&self, folder: &str);
    fn log(&self, line: &str);
}

/// Whether `program`, which the entry in `hive` starts, is the desktop app of an install
/// that was removed: by our program's own name, and where neither it nor an install's daemon
/// is any more. An app that is there stays in the entry, whoever has put it there, and so
/// does one that is only away for a moment beside its daemon.
fn of_a_removed_install(m: &impl Place, hive: &str, program: &str) -> bool {
    let Some((folder, name)) = program.rsplit_once('\\') else {
        return false;
    };
    let beside = format!("{folder}\\{DAEMON}");
    same(name, APP) && drive(program).is_some() && m.are_gone(hive, [program.into(), beside])
}

pub fn sweep(m: &impl Place, plan: &Plan) {
    let folder = &plan.folder;
    for stays in m.end_the_app(folder) {
        m.log(&format!("sweep: the desktop app does not end: {stays}"));
    }
    let (mut gone, mut kept) = (0, Vec::new());
    for name in m.names(folder).into_iter().filter(|name| plan.ours(name)) {
        match m.remove(&format!("{folder}\\{name}")) {
            Ok(()) => gone += 1,
            Err(why) => kept.push(format!("{name} ({why})")),
        }
    }
    m.log(&format!("sweep: {gone} files deleted"));
    if !kept.is_empty() {
        m.log(&format!("sweep: still there: {}", kept.join(", ")));
    }
    let rest = m.names(folder);
    if m.is_there(folder) {
        if rest.is_empty() {
            if let Err(why) = m.remove_folder(folder) {
                m.log(&format!("sweep: the empty folder stays: {why}"));
            }
        } else {
            let others = rest.iter().filter(|name| !plan.ours(name)).count();
            m.log(&format!(
                "sweep: the folder stays: {others} files in it are not Roomler's"
            ));
        }
    }
    if plan.whole {
        m.clear_the_account(plan);
    }
    let app = format!("{folder}\\{APP}");
    for (hive, entry) in m.entries() {
        let Some(program) = program(&entry) else {
            continue;
        };
        // The entry of the app in this folder, and one whose program is gone from a fixed
        // disk: one that is there is another install's. The person's package has that
        // person's entry alone, and runs as that person. The machine's goes through the
        // entries of everybody who is signed in, and looks at no path in one of them itself.
        let gone = if same(program, &app) {
            !m.is_there(&app)
        } else if plan.whole {
            drive(program).is_some_and(|drive| m.is_fixed(drive)) && !m.is_there(program)
        } else {
            of_a_removed_install(m, &hive, program)
        };
        if !gone {
            continue;
        }
        match m.remove_entry(&hive) {
            Ok(()) => m.log(&format!("sweep: the sign-in entry in {hive} is gone")),
            Err(why) => m.log(&format!("sweep: the sign-in entry in {hive} stays: {why}")),
        }
    }
    m.remove_the_rule(folder);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    use super::*;

    const DIR: &str = r"C:\Users\a\AppData\Local\Programs\Roomler";
    const ELSEWHERE: &str = r"D:\tools\Roomler\roomler-desktop.exe";

    /// A machine in memory.
    #[derive(Default)]
    struct Pc {
        files: RefCell<BTreeSet<String>>,
        folder: RefCell<bool>,
        held: BTreeSet<String>,
        /// The app runs, and whether it can be ended.
        runs: RefCell<bool>,
        stubborn: bool,
        entries: RefCell<Vec<(String, String)>>,
        account: RefCell<u32>,
        rule: RefCell<u32>,
        /// What was looked for outside the folder.
        looked: RefCell<Vec<String>>,
        /// What was asked as the person of a hive, and what is there.
        asked: RefCell<Vec<(String, [String; 2])>>,
        theirs: Vec<&'static str>,
        said: RefCell<Vec<String>>,
    }

    fn pc(files: &[&str]) -> Pc {
        Pc {
            files: RefCell::new(files.iter().map(|name| name.to_string()).collect()),
            folder: RefCell::new(true),
            ..Pc::default()
        }
    }

    impl Pc {
        fn left(&self) -> Vec<String> {
            self.files.borrow().iter().cloned().collect()
        }
    }

    impl Place for Pc {
        fn names(&self, _: &str) -> Vec<String> {
            self.left()
        }
        fn is_there(&self, path: &str) -> bool {
            match path.strip_prefix(DIR) {
                Some("") => *self.folder.borrow(),
                Some(name) => self.files.borrow().contains(&name[1..]),
                None => {
                    self.looked.borrow_mut().push(path.to_string());
                    path == ELSEWHERE
                }
            }
        }
        fn is_fixed(&self, drive: &str) -> bool {
            assert!(drive.len() == 3 && drive.ends_with(":\\"), "{drive}");
            drive != "N:\\"
        }
        fn are_gone(&self, hive: &str, paths: [String; 2]) -> bool {
            let none = !paths
                .iter()
                .any(|path| self.theirs.contains(&path.as_str()));
            self.asked.borrow_mut().push((hive.into(), paths));
            hive.starts_with("S-1-5-21-") && none
        }
        fn end_the_app(&self, _: &str) -> Vec<String> {
            if self.stubborn {
                return vec!["roomler-desktop.exe (4711)".into()];
            }
            self.runs.replace(false);
            Vec::new()
        }
        fn remove(&self, path: &str) -> Result<(), String> {
            let name = &path[DIR.len() + 1..];
            if self.held.contains(name) || (*self.runs.borrow() && name == APP) {
                return Err("in use".into());
            }
            self.files.borrow_mut().remove(name);
            Ok(())
        }
        fn remove_folder(&self, _: &str) -> Result<(), String> {
            assert!(self.files.borrow().is_empty());
            self.folder.replace(false);
            Ok(())
        }
        fn clear_the_account(&self, _: &Plan) {
            *self.account.borrow_mut() += 1;
        }
        fn entries(&self) -> Vec<(String, String)> {
            self.entries.borrow().clone()
        }
        fn remove_entry(&self, hive: &str) -> Result<(), String> {
            self.entries.borrow_mut().retain(|(of, _)| of != hive);
            Ok(())
        }
        fn remove_the_rule(&self, folder: &str) {
            assert_eq!(folder, DIR);
            *self.rule.borrow_mut() += 1;
        }
        fn log(&self, line: &str) {
            self.said.borrow_mut().push(line.to_string());
        }
    }

    fn entry(hive: &str, program: &str) -> (String, String) {
        (hive.into(), format!("\"{program}\" --autostart"))
    }

    fn plan(whole: bool) -> Plan {
        Plan {
            whole,
            folder: DIR.into(),
            shortcut: whole.then(|| r"C:\Users\a\Roomler\Roomler.lnk".into()),
            files: vec!["roomler.exe".into(), "roomlerd.exe".into()],
        }
    }

    #[test]
    fn the_plan_comes_back_as_it_was_and_never_for_a_root() {
        for whole in [true, false] {
            assert_eq!(Plan::decode(&plan(whole).encode()), Some(plan(whole)));
        }
        for wrong in [
            "",
            "whole",
            r"other|C:\a\b|-|x",
            r"whole|C:\|-|x",
            r"whole|C:\Windows|-|x",
            r"whole|Programs\Roomler\x|-|x",
            r"whole|C:\a\b\|-|x",
        ] {
            assert_eq!(Plan::decode(wrong), None, "{wrong}");
        }
    }

    /// The boxes of #5368 and #5356: everything of ours goes, also while the app runs.
    #[test]
    fn an_uninstall_takes_all_that_is_ours() {
        let pc = pc(&[
            "roomler.exe",
            "roomlerd.exe",
            "roomlerd.exe.00c0ffee.old",
            "roomler-desktop.exe",
            "roomler-desktop.exe.version",
            "roomler-desktop.exe.old",
            "roomler-desktop.exe.old.12",
        ]);
        pc.runs.replace(true);
        pc.entries.replace(vec![(
            "HKCU".into(),
            format!("\"{DIR}\\{APP}\" --autostart"),
        )]);
        sweep(&pc, &plan(true));
        assert_eq!(pc.left(), Vec::<String>::new());
        assert!(!*pc.folder.borrow());
        assert_eq!(*pc.entries.borrow(), []);
        assert_eq!((*pc.account.borrow(), *pc.rule.borrow()), (1, 1));
    }

    #[test]
    fn somebody_elses_file_stays_with_the_folder() {
        let pc = pc(&["roomlerd.exe", "notes.txt", "roomler-desktop.exe.bak"]);
        sweep(&pc, &plan(true));
        assert_eq!(pc.left(), ["notes.txt", "roomler-desktop.exe.bak"]);
        assert!(*pc.folder.borrow());
        let said = pc.said.borrow().join("\n");
        assert!(said.contains("2 files in it are not Roomler's"), "{said}");
    }

    /// The per-Machine package's own files are Windows Installer's: one that is still
    /// there waits for the next start.
    #[test]
    fn the_machines_package_takes_the_app_alone() {
        let pc = pc(&["roomlerd.exe", "roomler-desktop.exe"]);
        sweep(&pc, &plan(false));
        assert_eq!(pc.left(), ["roomlerd.exe"]);
        assert_eq!((*pc.account.borrow(), *pc.rule.borrow()), (0, 1));
    }

    #[test]
    fn an_app_that_does_not_end_stops_nothing_else() {
        let mut pc = pc(&["roomler.exe", "roomler-desktop.exe"]);
        pc.stubborn = true;
        pc.runs.replace(true);
        let entries = vec![entry("HKCU", &format!("{DIR}\\{APP}"))];
        pc.entries.replace(entries.clone());
        sweep(&pc, &plan(true));
        assert_eq!(pc.left(), ["roomler-desktop.exe"]);
        assert_eq!(*pc.entries.borrow(), entries);
        assert_eq!((*pc.account.borrow(), *pc.rule.borrow()), (1, 1));
        let said = pc.said.borrow().join("\n");
        assert!(said.contains("does not end"), "{said}");
        assert!(said.contains("roomler-desktop.exe (in use)"), "{said}");
    }

    #[test]
    fn another_installs_sign_in_entry_stays() {
        let pc = pc(&["roomler-desktop.exe"]);
        let other = ("HKLM".to_string(), format!("\"{ELSEWHERE}\" --autostart"));
        let odd = ("HKU".to_string(), "something a person wrote".to_string());
        let missing = (
            "HKCU".to_string(),
            r#""E:\gone\roomler-desktop.exe" --autostart"#.into(),
        );
        pc.entries
            .replace(vec![other.clone(), odd.clone(), missing]);
        sweep(&pc, &plan(true));
        assert_eq!(*pc.entries.borrow(), [other, odd]);
    }

    /// What another entry names, the machine's package looks at with the rights of the
    /// person whose entry it is, and never with its own.
    #[test]
    fn the_machines_package_goes_by_the_text_of_an_entry() {
        let pc = pc(&["roomler-desktop.exe"]);
        let others = [
            entry("S-1-5-21-3", r"\\nas\tools\roomler-desktop.exe"),
            entry("S-1-5-21-5", r"E:\gone\somebody-elses.exe"),
        ];
        let own = format!("{}\\{APP}", DIR.to_uppercase());
        let mut entries = vec![entry("HKLM", &own), entry("S-1-5-21-4", &own)];
        entries.extend(others.clone());
        pc.entries.replace(entries);
        sweep(&pc, &plan(false));
        assert_eq!(*pc.entries.borrow(), others);
        assert_eq!(*pc.looked.borrow(), Vec::<String>::new());
        assert_eq!(pc.asked.borrow().len(), 0);

        // The machine's own entry is nobody's, so there is nobody whose rights it has.
        let machines = [entry("HKLM", r"E:\gone\roomler-desktop.exe")];
        pc.entries.replace(machines.to_vec());
        sweep(&pc, &plan(false));
        assert_eq!(*pc.entries.borrow(), machines);
        assert_eq!(*pc.looked.borrow(), Vec::<String>::new());
        let asked = pc.asked.borrow();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].0, "HKLM");
    }

    /// #5356 — after the machine's package is gone, nobody who is signed in has an entry of
    /// ours that names a program that is not there. One that is there is never touched.
    #[test]
    fn the_machines_package_takes_a_persons_entry_whose_program_is_gone() {
        let mut pc = pc(&["roomler-desktop.exe"]);
        pc.theirs = vec![
            r"D:\here\roomler-desktop.exe",
            // The app is away for a moment, as in its own update: the install is there.
            r"D:\update\roomlerd.exe",
        ];
        let stay = [
            entry("S-1-5-21-2", r"D:\here\roomler-desktop.exe"),
            entry("S-1-5-21-3", r"D:\update\roomler-desktop.exe"),
            // Not signed in as far as Windows tells: a service's account.
            entry("S-1-5-19", r"E:\gone\roomler-desktop.exe"),
        ];
        let mut entries = vec![entry("S-1-5-21-1", r"E:\gone\Roomler-Desktop.exe")];
        entries.extend(stay.clone());
        pc.entries.replace(entries);
        sweep(&pc, &plan(false));
        assert_eq!(*pc.entries.borrow(), stay);
        assert_eq!(
            pc.asked.borrow()[0],
            (
                "S-1-5-21-1".to_string(),
                [
                    r"E:\gone\Roomler-Desktop.exe".to_string(),
                    r"E:\gone\roomlerd.exe".to_string()
                ]
            )
        );
        assert_eq!(*pc.looked.borrow(), Vec::<String>::new());
    }

    #[test]
    fn a_persons_entry_is_looked_up_on_a_fixed_disk_alone() {
        for elsewhere in [
            r"\\nas\tools\roomler-desktop.exe",
            r"\\?\C:\gone\roomler-desktop.exe",
            r"N:\gone\roomler-desktop.exe",
            r"gone\roomler-desktop.exe",
        ] {
            let pc = pc(&["roomler-desktop.exe"]);
            pc.entries.replace(vec![entry("HKCU", elsewhere)]);
            sweep(&pc, &plan(true));
            assert_eq!(*pc.entries.borrow(), [entry("HKCU", elsewhere)]);
            assert_eq!(*pc.looked.borrow(), Vec::<String>::new(), "{elsewhere}");
        }
    }

    #[test]
    fn only_the_apps_own_names_are_the_apps() {
        for name in ["", ".version", ".new", ".old", ".old.1", ".OLD.20"] {
            assert!(is_the_apps(&format!("{APP}{name}")), "{name}");
        }
        for name in [
            "roomler-desktop",
            "roomler-desktop.exe.old.",
            "roomler-desktop.exe.old.a",
            "my-roomler-desktop.exe",
        ] {
            assert!(!is_the_apps(name), "{name}");
        }
    }

    #[test]
    fn a_newer_version_keeps_the_folder_and_a_failed_one_does_not() {
        let other = |version: &str, installed, package| Other {
            version: version.into(),
            installed,
            package,
        };
        let leaves = |others: &[Other]| leave_it("0.4.9502", others, None, None).is_some();
        assert!(leaves(&[other("0.4.9503", true, true)]));
        assert!(leaves(&[other("0.4.9502", true, true)]));
        // What a failed update left: no package, or only advertised.
        assert!(!leaves(&[other("0.4.9503", true, false)]));
        assert!(!leaves(&[other("0.4.9503", false, true)]));
        // An older one goes by its own uninstall, and finds nothing.
        assert!(!leaves(&[other("0.4.9501", true, true)]));
        assert!(!leaves(&[]));
        let there = |there, packed| leave_it("0.4.9502", &[], there, packed).is_some();
        assert!(there(Some("0.4.9503.0"), Some("0.4.9502.0")));
        assert!(!there(Some("0.4.9502.0"), Some("0.4.9502.0")));
        assert!(!there(Some("0.4.9501.0"), Some("0.4.9502.0")));
        assert!(!there(None, Some("0.4.9502.0")));
    }

    #[test]
    fn the_path_loses_our_entry_alone() {
        let path = format!(r"%USERPROFILE%\bin;{DIR}\;C:\x;{};", DIR.to_uppercase());
        assert_eq!(
            without(&path, DIR).as_deref(),
            Some(r"%USERPROFILE%\bin;C:\x;")
        );
        assert_eq!(without(DIR, DIR).as_deref(), Some(""));
        assert_eq!(without(&format!(r"{DIR}\sub;C:\x"), DIR), None);
    }

    #[test]
    fn a_sign_in_entry_names_its_program_in_quotes() {
        assert_eq!(
            program(r#""C:\a b\x.exe" --autostart"#),
            Some(r"C:\a b\x.exe")
        );
        for odd in ["", "\"", "\"\"", r"C:\a\x.exe --autostart"] {
            assert_eq!(program(odd), None, "{odd}");
        }
    }
}
